//! PDF read/write integration tests.

use std::io::{Cursor, Read as _};
use std::sync::Arc;

use ofdbox_folio_ir::{
    AnnotationAction, AnnotationActionValue, AnnotationElement, AnnotationInfo, Attachment,
    AttachmentId, AttachmentInfo, BlendMode, CcittImage, Clip, ColorSource, ColorSourceSpace,
    DateTime, DocumentSource, Element, FillRule, FixedDocument, FormFieldInfo, FormFieldWidgetInfo,
    GradientExtend, GradientStop, Group, ImageAsset, ImageColorSpace, ImageEffect, ImageElement,
    ImageFormat, LinearGradient, LinkArea, LinkTarget, Matrix, MeshFill, MeshPoint, Metadata,
    NativeFill, OptionalContentConfigurationInfo, OptionalContentElement, OptionalContentGroupInfo,
    OptionalContentProperties, OptionalContentUsageInfo, OptionalContentUsageValue,
    OutputIntentInfo, Page, PageInfo, Paint, Path, PathElement, PatternFill, PatternReflect, Point,
    RadialGradient, RadialShading, RawImage, Rect, ResourceStore, Rgba, Rotation, SampledTint,
    Scene, Size, SoftMask, SoftMaskMode, TemplateId, TemplateLayer, TemplateZOrder, TilingElement,
};
#[cfg(windows)]
use ofdbox_folio_ir::{Cluster, FontAsset, Glyph, GlyphRun, TextElement};
use ofdbox_folio_pdf::{PdfBackend, PdfOptions, probe, write_fixed};
#[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
use ofdbox_folio_render::{CpuRenderer, RasterTarget};

#[cfg(feature = "lopdf-pdf")]
type TestReader = ofdbox_folio_pdf::PdfDocument;
#[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
type TestReader = ofdbox_folio_pdf::hayro::HayroPdfDocument;

/// Opens a PDF with whichever reader is the default for this test build.
fn open_reader(
    bytes: Vec<u8>,
    password: Option<&str>,
) -> Result<TestReader, ofdbox_folio_pdf::PdfError> {
    #[cfg(feature = "lopdf-pdf")]
    {
        ofdbox_folio_pdf::PdfDocument::open_bytes(
            bytes,
            ofdbox_folio_pdf::PdfReadOptions {
                password: password.map(str::to_owned),
                ..Default::default()
            },
        )
    }
    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        ofdbox_folio_pdf::hayro::HayroPdfDocument::open_bytes_with_fonts_and_password(
            bytes, None, password,
        )
    }
}

fn scene() -> Scene {
    Scene {
        size: Size::new(100.0, 100.0),
        root: Group::default(),
        diagnostics: Vec::new(),
    }
}

fn page(scene: Scene) -> Page {
    Page::new(
        PageInfo {
            media_box: Rect::new(0.0, 0.0, 100.0, 100.0),
            crop_box: Rect::new(0.0, 0.0, 100.0, 100.0),
            rotation: Rotation::None,
            label: None,
        },
        scene,
    )
}

fn fixed(scene: Scene) -> FixedDocument {
    let mut document = FixedDocument::default();
    document.pages.push(page(scene));
    document
}

fn rect_path(scene: &mut Scene) {
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
        stroke: None,
        rule: FillRule::NonZero,
    }));
}

fn count_paths(group: &Group) -> usize {
    group.children.iter().map(count_paths_element).sum()
}

fn count_paths_element(element: &Element) -> usize {
    match element {
        Element::Group(group) => count_paths(group),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().map(count_paths_element).sum()
        }
        Element::Path(_) => 1,
        _ => 0,
    }
}

fn any_group(group: &Group, predicate: &impl Fn(&Group) -> bool) -> bool {
    predicate(group)
        || group
            .children
            .iter()
            .any(|element| any_group_element(element, predicate))
}

fn any_group_element(element: &Element, predicate: &impl Fn(&Group) -> bool) -> bool {
    match element {
        Element::Group(group) => any_group(group, predicate),
        Element::Annotation(annotation) => any_group(&annotation.appearance, predicate),
        Element::OptionalContent(optional) => optional
            .children
            .iter()
            .any(|child| any_group_element(child, predicate)),
        _ => false,
    }
}

fn path_rect(x: f64, y: f64, width: f64, height: f64, color: Rgba) -> Element {
    let mut path = Path::new();
    path.move_to(Point::new(x, y));
    path.line_to(Point::new(x + width, y));
    path.line_to(Point::new(x + width, y + height));
    path.line_to(Point::new(x, y + height));
    path.close();
    Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(color)),
        stroke: None,
        rule: FillRule::NonZero,
    })
}

#[test]
fn writes_annotation_appearance_into_page_content() {
    let mut appearance_path = Path::new();
    appearance_path.move_to(Point::new(0.0, 0.0));
    appearance_path.line_to(Point::new(20.0, 0.0));
    appearance_path.line_to(Point::new(20.0, 10.0));
    appearance_path.line_to(Point::new(0.0, 10.0));
    appearance_path.close();
    let appearance = Group {
        children: vec![Element::Path(PathElement {
            path: Arc::new(appearance_path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 255))),
            stroke: None,
            rule: FillRule::NonZero,
        })],
        ..Group::default()
    };
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Annotation(AnnotationElement {
            info: AnnotationInfo {
                rect: Rect::new(30.0, 40.0, 20.0, 10.0),
                flags: 1 << 2,
                has_appearance: true,
                ..AnnotationInfo::default()
            },
            appearance,
            parameters: Vec::new(),
        }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let mut document = open_reader(pdf, None).expect("open");
    let page = document.load_page(0).expect("page");
    assert_eq!(count_paths(&page.content.root), 1);
}

#[test]
fn writes_native_pdf_annotations() {
    let appearance = Group {
        children: vec![path_rect(0.0, 0.0, 20.0, 10.0, Rgba::from_rgb(0, 0, 255))],
        ..Group::default()
    };
    let modified = DateTime {
        year: 2026,
        month: 2,
        day: 3,
        hour: 4,
        minute: 5,
        second: 6,
        utc_offset_minutes: 0,
    };
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Annotation(AnnotationElement {
            info: AnnotationInfo {
                page: Some(0),
                subtype: "Square".to_owned(),
                rect: Rect::new(30.0, 40.0, 20.0, 10.0),
                contents: Some("Note".to_owned()),
                author: Some("Bob".to_owned()),
                name: Some("note-1".to_owned()),
                appearance_state: Some("On".to_owned()),
                flags: 4,
                has_appearance: true,
                color: Some(Rgba::from_rgb(255, 0, 0)),
                opacity: Some(0.5),
                modified_at: Some(modified),
                border_width: Some(2.0),
                border_dash: vec![4.0, 2.0],
                additional_actions: Vec::new(),
                actions: vec![
                    AnnotationAction {
                        event: "A".to_owned(),
                        kind: "URI".to_owned(),
                        target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                        parameters: Vec::new(),
                        next: Vec::new(),
                    },
                    AnnotationAction {
                        event: "E".to_owned(),
                        kind: "JavaScript".to_owned(),
                        target: None,
                        parameters: vec![(
                            "JS".to_owned(),
                            AnnotationActionValue::Text("app.alert('hi')".to_owned()),
                        )],
                        next: vec![AnnotationAction {
                            event: "E".to_owned(),
                            kind: "Named".to_owned(),
                            target: None,
                            parameters: vec![(
                                "N".to_owned(),
                                AnnotationActionValue::Name("NextPage".to_owned()),
                            )],
                            next: Vec::new(),
                        }],
                    },
                    AnnotationAction {
                        event: "U".to_owned(),
                        kind: "GoTo".to_owned(),
                        target: Some(LinkTarget::Page(0)),
                        parameters: Vec::new(),
                        next: Vec::new(),
                    },
                    AnnotationAction {
                        event: "X".to_owned(),
                        kind: "SubmitForm".to_owned(),
                        target: None,
                        parameters: vec![
                            (
                                "F".to_owned(),
                                AnnotationActionValue::Dictionary(vec![(
                                    "F".to_owned(),
                                    AnnotationActionValue::Text("dest.pdf".to_owned()),
                                )]),
                            ),
                            (
                                "Fields".to_owned(),
                                AnnotationActionValue::Array(vec![
                                    AnnotationActionValue::Text("field_a".to_owned()),
                                    AnnotationActionValue::Text("field_b".to_owned()),
                                ]),
                            ),
                        ],
                        next: Vec::new(),
                    },
                ],
                parameters: Vec::new(),
            },
            appearance,
            parameters: vec![
                (
                    "custom".to_owned(),
                    AnnotationActionValue::Text("value".to_owned()),
                ),
                (
                    "array".to_owned(),
                    AnnotationActionValue::Array(vec![
                        AnnotationActionValue::Text("a".to_owned()),
                        AnnotationActionValue::Number("1.5".to_owned()),
                    ]),
                ),
                (
                    "dictionary".to_owned(),
                    AnnotationActionValue::Dictionary(vec![
                        (
                            "name".to_owned(),
                            AnnotationActionValue::Name("Thing".to_owned()),
                        ),
                        (
                            "nested".to_owned(),
                            AnnotationActionValue::Array(vec![
                                AnnotationActionValue::Boolean(true),
                                AnnotationActionValue::Null,
                            ]),
                        ),
                    ]),
                ),
            ],
        }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Annots ["), "{text}");
    assert!(text.contains("/Type /Annot /Subtype /Square"), "{text}");
    assert!(text.contains("/Contents (Note)"), "{text}");
    assert!(text.contains("/T (Bob)"), "{text}");
    assert!(text.contains("/NM (note-1)"), "{text}");
    assert!(text.contains("/AS /On"), "{text}");
    assert!(text.contains("/C [1 0 0]"), "{text}");
    assert!(text.contains("/array [(a) 1.5]"), "{text}");
    assert!(
        text.contains("/dictionary << /name /Thing /nested [true null] >>"),
        "{text}"
    );
    assert!(text.contains("/CA 0.5"), "{text}");
    assert!(
        text.contains("/A << /S /URI /URI (https://example.test) >>"),
        "{text}"
    );
    assert!(text.contains("/AA << /E << /S /JavaScript"), "{text}");
    assert!(
        text.contains("/Next << /S /Named /N /NextPage >>"),
        "{text}"
    );
    assert!(text.contains("/U << /S /GoTo /D ["), "{text}");
    assert!(
        text.contains(
            "/X << /S /SubmitForm /F << /F (dest.pdf) >> /Fields [(field_a) (field_b)] >>"
        ),
        "{text}"
    );
    assert!(text.contains("/custom (value)"), "{text}");
    assert!(text.contains("/M (D:20260203040506+00'00')"), "{text}");
    assert!(text.contains("/Border [0 0 2 [ 4 2 ]]"), "{text}");
    assert!(text.contains("/AP << /N "), "{text}");
    assert!(
        text.contains("/Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 56.6929 28.3465]"),
        "{text}"
    );

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let annotations = reader.info().annotations.clone();
        assert_eq!(annotations.len(), 1, "annotations: {annotations:?}");
        let note = &annotations[0];
        assert_eq!(note.page, Some(0));
        assert_eq!(note.subtype, "Square");
        assert_eq!(note.contents.as_deref(), Some("Note"));
        assert_eq!(note.author.as_deref(), Some("Bob"));
        assert_eq!(note.name.as_deref(), Some("note-1"));
        assert_eq!(note.appearance_state.as_deref(), Some("On"));
        assert_eq!(note.flags, 4);
        assert!(note.has_appearance);
        assert_eq!(note.color, Some(Rgba::from_rgb(255, 0, 0)));
        assert_eq!(note.opacity, Some(0.5));
        assert_eq!(note.modified_at, Some(modified));
        assert_eq!(note.border_width, Some(2.0));
        assert_eq!(note.border_dash, vec![4.0, 2.0]);
        assert_eq!(
            note.actions,
            vec![
                AnnotationAction {
                    event: "A".to_owned(),
                    kind: "URI".to_owned(),
                    target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                    parameters: Vec::new(),
                    next: Vec::new(),
                },
                AnnotationAction {
                    event: "E".to_owned(),
                    kind: "JavaScript".to_owned(),
                    target: None,
                    parameters: vec![(
                        "JS".to_owned(),
                        AnnotationActionValue::Text("app.alert('hi')".to_owned()),
                    )],
                    next: vec![AnnotationAction {
                        event: "E".to_owned(),
                        kind: "Named".to_owned(),
                        target: None,
                        parameters: vec![(
                            "N".to_owned(),
                            AnnotationActionValue::Name("NextPage".to_owned()),
                        )],
                        next: Vec::new(),
                    }],
                },
                AnnotationAction {
                    event: "U".to_owned(),
                    kind: "GoTo".to_owned(),
                    target: Some(LinkTarget::Page(0)),
                    parameters: Vec::new(),
                    next: Vec::new(),
                },
                AnnotationAction {
                    event: "X".to_owned(),
                    kind: "SubmitForm".to_owned(),
                    target: None,
                    parameters: vec![
                        (
                            "F".to_owned(),
                            AnnotationActionValue::Dictionary(vec![(
                                "F".to_owned(),
                                AnnotationActionValue::Text("dest.pdf".to_owned()),
                            )]),
                        ),
                        (
                            "Fields".to_owned(),
                            AnnotationActionValue::Array(vec![
                                AnnotationActionValue::Text("field_a".to_owned()),
                                AnnotationActionValue::Text("field_b".to_owned()),
                            ]),
                        ),
                    ],
                    next: Vec::new(),
                },
            ]
        );
        assert_eq!(
            note.additional_actions,
            vec!["E".to_owned(), "U".to_owned(), "X".to_owned()]
        );
        assert_eq!(
            note.parameters,
            vec![
                (
                    "array".to_owned(),
                    AnnotationActionValue::Array(vec![
                        AnnotationActionValue::Text("a".to_owned()),
                        AnnotationActionValue::Number("1.5".to_owned()),
                    ])
                ),
                (
                    "custom".to_owned(),
                    AnnotationActionValue::Text("value".to_owned())
                ),
                (
                    "dictionary".to_owned(),
                    AnnotationActionValue::Dictionary(vec![
                        (
                            "name".to_owned(),
                            AnnotationActionValue::Name("Thing".to_owned())
                        ),
                        (
                            "nested".to_owned(),
                            AnnotationActionValue::Array(vec![
                                AnnotationActionValue::Boolean(true),
                                AnnotationActionValue::Null,
                            ])
                        ),
                    ])
                ),
            ]
        );
        let mm = 72.0 / 25.4;
        assert!(
            (note.rect.x - 30.0 * mm).abs() < 1.0e-3,
            "rect: {:?}",
            note.rect
        );
        assert!(
            (note.rect.y - (100.0 - 50.0) * mm).abs() < 1.0e-3,
            "rect: {:?}",
            note.rect
        );
        assert!(
            (note.rect.width - 20.0 * mm).abs() < 1.0e-3,
            "rect: {:?}",
            note.rect
        );
        assert!(
            (note.rect.height - 10.0 * mm).abs() < 1.0e-3,
            "rect: {:?}",
            note.rect
        );

        let page = reader.load_page(0).expect("page");
        assert_eq!(
            count_paths(&page.content.root),
            1,
            "annotation appearance should be drawn once from /AP"
        );
        assert!(any_group(&page.content.root, &|group: &Group| {
            (group.opacity - 0.5).abs() < 1.0e-6
        }));
    }
}

#[test]
fn writes_nested_translated_pdf_annotations() {
    let mut scene = scene();
    let mut group = Group::new(Matrix::translate(15.0, 20.0));
    group.children.push(Element::Annotation(sample_annotation(
        Rect::new(20.0, 30.0, 20.0, 10.0),
        "Square",
    )));
    scene.root.children.push(Element::Group(group));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Annots ["), "{text}");
    assert!(text.contains("/Type /Annot /Subtype /Square"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let annotations = reader.info().annotations.clone();
        assert_eq!(annotations.len(), 1, "annotations: {annotations:?}");
        let annotation = &annotations[0];
        assert_eq!(annotation.subtype, "Square");
        let mm = 72.0 / 25.4;
        assert!((annotation.rect.x - 35.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.y - 40.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.width - 20.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.height - 10.0 * mm).abs() < 1.0e-3);
        let page = reader.load_page(0).expect("page");
        assert_eq!(count_paths(&page.content.root), 1);
    }
}

#[test]
fn writes_nested_scaled_pdf_annotations() {
    let mut scene = scene();
    let mut group = Group::new(Matrix::scale(2.0, 2.0));
    group.children.push(Element::Annotation(sample_annotation(
        Rect::new(10.0, 10.0, 10.0, 5.0),
        "Square",
    )));
    scene.root.children.push(Element::Group(group));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Annots ["), "{text}");
    assert!(text.contains("/Type /Annot /Subtype /Square"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let annotations = reader.info().annotations.clone();
        assert_eq!(annotations.len(), 1, "annotations: {annotations:?}");
        let annotation = &annotations[0];
        assert_eq!(annotation.subtype, "Square");
        let mm = 72.0 / 25.4;
        assert!((annotation.rect.x - 20.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.y - 70.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.width - 20.0 * mm).abs() < 1.0e-3);
        assert!((annotation.rect.height - 10.0 * mm).abs() < 1.0e-3);
        let page = reader.load_page(0).expect("page");
        assert_eq!(count_paths(&page.content.root), 1);
    }
}

fn sample_annotation(rect: Rect, subtype: &str) -> AnnotationElement {
    let appearance = Group {
        children: vec![path_rect(
            0.0,
            0.0,
            rect.width,
            rect.height,
            Rgba::from_rgb(0, 0, 255),
        )],
        ..Group::default()
    };
    AnnotationElement {
        info: AnnotationInfo {
            subtype: subtype.to_owned(),
            rect,
            has_appearance: true,
            ..AnnotationInfo::default()
        },
        appearance,
        parameters: Vec::new(),
    }
}

#[test]
fn writes_optional_content_groups() {
    let mut inner = scene();
    rect_path(&mut inner);
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::OptionalContent(OptionalContentElement {
            groups: vec!["Layer 1".to_owned()],
            visible: true,
            children: inner.root.children,
        }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/OCProperties"));
    assert!(text.contains("/Type /OCG"));
    assert!(text.contains("(Layer 1)"));
    assert!(text.contains("/Properties"));
    assert!(text.contains("/OC /OC0 BDC"));
    assert!(text.contains("\nEMC\n"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf.clone(), None).expect("open");
        let groups = &reader.info().optional_content_groups;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Layer 1");
        let page = reader.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .expect("optional content");
        assert_eq!(optional.groups, vec!["Layer 1".to_owned()]);
        assert_eq!(optional.children.len(), 1);

        let mut hidden = open_reader(pdf, None).expect("open");
        assert!(hidden.set_optional_content_group_visibility("Layer 1", false));
        let page = hidden.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .expect("hidden optional content");
        assert!(!optional.visible);
        assert_eq!(optional.groups, vec!["Layer 1".to_owned()]);
        assert_eq!(count_paths(&page.content.root), 0);
    }
}

#[test]
fn writes_optional_content_memberships() {
    let mut inner = scene();
    rect_path(&mut inner);
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::OptionalContent(OptionalContentElement {
            groups: vec!["One".to_owned(), "Two".to_owned()],
            visible: true,
            children: inner.root.children,
        }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Type /OCMD"));
    assert!(text.contains("/P /AnyOn"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let groups = &reader.info().optional_content_groups;
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "One");
        assert_eq!(groups[1].name, "Two");
        assert!(groups[0].visible);
        assert!(groups[1].visible);
        let page = reader.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .expect("optional content");
        assert_eq!(optional.groups, vec!["One".to_owned(), "Two".to_owned()]);
        assert_eq!(optional.children.len(), 1);
    }
}

#[test]
fn writes_hidden_optional_content() {
    let mut inner = scene();
    rect_path(&mut inner);
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::OptionalContent(OptionalContentElement {
            groups: vec!["Hidden Layer".to_owned()],
            visible: false,
            children: inner.root.children,
        }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Type /OCG"), "{text}");
    assert!(text.contains("/OFF ["), "{text}");
    assert!(!text.contains("/P /AllOff"), "{text}");
    assert!(text.contains("/OC /OH0 BDC"), "{text}");
    assert!(text.contains("(Hidden Layer)"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let groups = &reader.info().optional_content_groups;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Hidden Layer");
        assert!(!groups[0].visible);
        let page = reader.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .expect("hidden optional content");
        assert_eq!(optional.groups, vec!["Hidden Layer".to_owned()]);
        assert!(!optional.visible);
        assert_eq!(optional.children.len(), 1);
        assert_eq!(count_paths(&page.content.root), 0);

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
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        assert_eq!(red, 0, "hidden optional content must not render by default");

        assert!(reader.set_optional_content_group_visibility("Hidden Layer", true));
        let page = reader.load_page(0).expect("toggled page");
        assert_eq!(
            count_paths(&page.content.root),
            1,
            "toggling the inferred default-off group on should reveal its content"
        );
    }
}

#[test]
fn writes_optional_content_metadata_and_hidden_custom_states() {
    let mut visible_inner = scene();
    rect_path(&mut visible_inner);
    let mut hidden_inner = scene();
    rect_path(&mut hidden_inner);
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::OptionalContent(OptionalContentElement {
            groups: vec!["One".to_owned()],
            visible: true,
            children: visible_inner.root.children,
        }));
    scene
        .root
        .children
        .push(Element::OptionalContent(OptionalContentElement {
            groups: vec!["Two".to_owned()],
            visible: false,
            children: hidden_inner.root.children,
        }));
    let mut document = fixed(scene);
    document.optional_content_groups = vec![
        OptionalContentGroupInfo {
            name: "One".to_owned(),
            visible: true,
            locked: true,
            intents: vec!["Design".to_owned(), "View".to_owned()],
            usage: OptionalContentUsageInfo {
                creator: Some("Writer".to_owned()),
                creator_subtype: Some("Artwork".to_owned()),
                creator_extra: vec![
                    (
                        "Application".to_owned(),
                        OptionalContentUsageValue::Text("Writer".to_owned()),
                    ),
                    ("Draft".to_owned(), OptionalContentUsageValue::Boolean(true)),
                    (
                        "Mode".to_owned(),
                        OptionalContentUsageValue::Name("Design".to_owned()),
                    ),
                    (
                        "Version".to_owned(),
                        OptionalContentUsageValue::Number("2".to_owned()),
                    ),
                    (
                        "Meta".to_owned(),
                        OptionalContentUsageValue::Dictionary(vec![
                            (
                                "Author".to_owned(),
                                OptionalContentUsageValue::Text("Writer".to_owned()),
                            ),
                            (
                                "Flags".to_owned(),
                                OptionalContentUsageValue::Array(vec![
                                    OptionalContentUsageValue::Boolean(true),
                                    OptionalContentUsageValue::Name("View".to_owned()),
                                ]),
                            ),
                        ]),
                    ),
                    (
                        "Tags".to_owned(),
                        OptionalContentUsageValue::Array(vec![
                            OptionalContentUsageValue::Text("tag".to_owned()),
                            OptionalContentUsageValue::Name("Design".to_owned()),
                            OptionalContentUsageValue::Number("2".to_owned()),
                            OptionalContentUsageValue::Null,
                        ]),
                    ),
                ],
                zoom_min: Some(0.5),
                zoom_max: Some(4.0),
                language: Some("en-US".to_owned()),
                language_preferred: Some("ON".to_owned()),
                export_state: Some("ON".to_owned()),
                print_subtype: Some("Watermark".to_owned()),
                print_state: Some("OFF".to_owned()),
                view_state: Some("ON".to_owned()),
                user_type: Some("Ind".to_owned()),
                user_names: vec!["Alice".to_owned(), "Bob".to_owned()],
                page_element: Some("HF".to_owned()),
            },
        },
        OptionalContentGroupInfo {
            name: "Two".to_owned(),
            visible: false,
            locked: false,
            intents: vec!["View".to_owned()],
            usage: OptionalContentUsageInfo {
                language: Some("fr-FR".to_owned()),
                user_type: Some("Org".to_owned()),
                user_names: vec!["Example Org".to_owned()],
                ..OptionalContentUsageInfo::default()
            },
        },
    ];
    document.optional_content_configurations = vec![OptionalContentConfigurationInfo {
        name: Some("Alternate".to_owned()),
        base_state: Some("OFF".to_owned()),
        on: vec!["Two".to_owned()],
        off: vec!["One".to_owned()],
        order: vec!["Two".to_owned(), "One".to_owned()],
        locked: vec!["Two".to_owned()],
        rbgroups: vec![vec!["One".to_owned(), "Two".to_owned()]],
        list_mode: Some("VisiblePages".to_owned()),
    }];
    document.optional_content_properties = OptionalContentProperties {
        rbgroups: vec![vec!["One".to_owned(), "Two".to_owned()]],
        list_mode: Some("AllPages".to_owned()),
    };
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Locked ["), "{text}");
    assert!(text.contains("/Intent [/Design /View]"), "{text}");
    assert!(text.contains("/Intent [/View]"), "{text}");
    assert!(text.contains("/Usage <<"), "{text}");
    assert!(
        text.contains("/CreatorInfo << /Creator (Writer) /Subtype /Artwork /"),
        "{text}"
    );
    assert!(text.contains("/Application (Writer)"), "{text}");
    assert!(text.contains("/Draft true"), "{text}");
    assert!(text.contains("/Mode /Design"), "{text}");
    assert!(text.contains("/Version 2"), "{text}");
    assert!(
        text.contains("/Meta << /Author (Writer) /Flags [true /View] >>"),
        "{text}"
    );
    assert!(text.contains("/Tags [(tag) /Design 2 null]"), "{text}");
    assert!(text.contains("/Zoom << /min 0.5 /max 4 >>"), "{text}");
    assert!(
        text.contains("/Language << /Lang (en-US) /Preferred /ON >>"),
        "{text}"
    );
    assert!(text.contains("/Language << /Lang (fr-FR) >>"), "{text}");
    assert!(text.contains("/Export << /ExportState /ON >>"), "{text}");
    assert!(
        text.contains("/Print << /Subtype /Watermark /PrintState /OFF >>"),
        "{text}"
    );
    assert!(text.contains("/View << /ViewState /ON >>"), "{text}");
    assert!(
        text.contains("/User << /Type /Ind /Name [(Alice) (Bob)] >>"),
        "{text}"
    );
    assert!(
        text.contains("/User << /Type /Org /Name (Example Org) >>"),
        "{text}"
    );
    assert!(text.contains("/PageElement << /Subtype /HF >>"), "{text}");
    assert!(text.contains("/RBGroups [["), "{text}");
    assert!(text.contains("/ListMode /AllPages"), "{text}");
    assert!(text.contains("/ListMode /VisiblePages"), "{text}");
    assert!(
        text.contains("/Configs [<< /Name (Alternate) /BaseState /OFF /ON ["),
        "{text}"
    );
    assert!(!text.contains("/P /AllOff"), "{text}");
    assert!(text.contains("/OC /OH1 BDC"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf.clone(), None).expect("open");
        let info = reader.info().clone();
        assert_eq!(info.optional_content_groups.len(), 2);
        assert_eq!(info.optional_content_groups[0].name, "One");
        assert!(info.optional_content_groups[0].visible);
        assert!(info.optional_content_groups[0].locked);
        assert_eq!(
            info.optional_content_groups[0].intents,
            vec!["Design".to_owned(), "View".to_owned()]
        );
        assert_eq!(info.optional_content_groups[1].name, "Two");
        assert!(!info.optional_content_groups[1].visible);
        assert!(!info.optional_content_groups[1].locked);
        assert_eq!(
            info.optional_content_groups[1].intents,
            vec!["View".to_owned()]
        );
        let usage = &info.optional_content_groups[0].usage;
        assert_eq!(usage.creator.as_deref(), Some("Writer"));
        assert_eq!(usage.creator_subtype.as_deref(), Some("Artwork"));
        assert_eq!(
            usage.creator_extra,
            vec![
                (
                    "Application".to_owned(),
                    OptionalContentUsageValue::Text("Writer".to_owned()),
                ),
                ("Draft".to_owned(), OptionalContentUsageValue::Boolean(true)),
                (
                    "Meta".to_owned(),
                    OptionalContentUsageValue::Dictionary(vec![
                        (
                            "Author".to_owned(),
                            OptionalContentUsageValue::Text("Writer".to_owned()),
                        ),
                        (
                            "Flags".to_owned(),
                            OptionalContentUsageValue::Array(vec![
                                OptionalContentUsageValue::Boolean(true),
                                OptionalContentUsageValue::Name("View".to_owned()),
                            ]),
                        ),
                    ]),
                ),
                (
                    "Mode".to_owned(),
                    OptionalContentUsageValue::Name("Design".to_owned()),
                ),
                (
                    "Tags".to_owned(),
                    OptionalContentUsageValue::Array(vec![
                        OptionalContentUsageValue::Text("tag".to_owned()),
                        OptionalContentUsageValue::Name("Design".to_owned()),
                        OptionalContentUsageValue::Number("2".to_owned()),
                        OptionalContentUsageValue::Null,
                    ]),
                ),
                (
                    "Version".to_owned(),
                    OptionalContentUsageValue::Number("2".to_owned()),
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
        assert_eq!(usage.user_type.as_deref(), Some("Org"));
        assert_eq!(usage.user_names, vec!["Example Org".to_owned()]);
        assert_eq!(info.optional_content_configurations.len(), 1);
        let configuration = &info.optional_content_configurations[0];
        assert_eq!(configuration.name.as_deref(), Some("Alternate"));
        assert_eq!(configuration.base_state.as_deref(), Some("OFF"));
        assert_eq!(configuration.on, vec!["Two".to_owned()]);
        assert_eq!(configuration.off, vec!["One".to_owned()]);
        assert_eq!(
            configuration.order,
            vec!["Two".to_owned(), "One".to_owned()]
        );
        assert_eq!(configuration.locked, vec!["Two".to_owned()]);
        assert_eq!(
            configuration.rbgroups,
            vec![vec!["One".to_owned(), "Two".to_owned()]]
        );
        assert_eq!(configuration.list_mode.as_deref(), Some("VisiblePages"));
        assert_eq!(
            info.optional_content_properties.rbgroups,
            vec![vec!["One".to_owned(), "Two".to_owned()]]
        );
        assert_eq!(
            info.optional_content_properties.list_mode.as_deref(),
            Some("AllPages")
        );

        let page = reader.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .filter_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(optional.len(), 2, "{:?}", page.content.root.children);
        assert_eq!(optional[0].groups, vec!["One".to_owned()]);
        assert!(optional[0].visible);
        assert_eq!(optional[1].groups, vec!["Two".to_owned()]);
        assert!(!optional[1].visible);
        assert_eq!(count_paths(&page.content.root), 1);

        let mut toggled = open_reader(pdf, None).expect("open");
        assert!(toggled.set_optional_content_group_visibility("Two", true));
        let page = toggled.load_page(0).expect("page");
        let optional = page
            .content
            .root
            .children
            .iter()
            .filter_map(|element| match element {
                Element::OptionalContent(optional) => Some(optional),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(optional.len(), 2);
        assert!(optional.iter().all(|optional| optional.visible));
        assert_eq!(count_paths(&page.content.root), 2);
    }
}

#[test]
fn writes_group_blend_mode() {
    let mut inner = scene();
    rect_path(&mut inner);
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        blend: BlendMode::Multiply,
        transform: Matrix::translate(5.0, 5.0),
        children: inner.root.children,
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Form"));
    assert!(text.contains("/Group << /S /Transparency"));
    assert!(text.contains("/BM /Multiply"));
    assert!(text.contains("/BM1 gs"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        assert!(any_group(&page.content.root, &|group| {
            group.blend == BlendMode::Multiply
        }));
    }
}

#[test]
fn writes_isolated_knockout_groups() {
    let mut inner = scene();
    rect_path(&mut inner);
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        blend: BlendMode::Multiply,
        isolated: true,
        knockout: true,
        children: inner.root.children,
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Form"));
    assert!(text.contains("/S /Transparency"));
    assert!(text.contains("/I true"));
    assert!(text.contains("/K true"));
    assert!(text.contains("/BM /Multiply"));
    assert!(text.contains("/BM1 gs"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        assert!(any_group(&page.content.root, &|group| {
            group.isolated && group.knockout
        }));
        assert!(any_group(&page.content.root, &|group| {
            group.blend == BlendMode::Multiply
        }));
    }
}

#[test]
fn writes_nested_transparency_group_bounds() {
    let inner = Group {
        transform: Matrix::translate(150.0, 150.0),
        isolated: true,
        children: vec![path_rect(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(0, 0, 255))],
        ..Group::default()
    };
    let outer = Group {
        transform: Matrix::new(0.5, 0.0, 0.0, 0.5, 0.0, 0.0),
        isolated: true,
        children: vec![Element::Group(inner)],
        ..Group::default()
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(outer));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.matches("/Subtype /Form").count() >= 2);

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let blue = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
            .count();
        assert!(blue > 0, "nested form content was clipped");
    }
}

#[test]
fn writes_soft_mask_group() {
    let mask = Group {
        isolated: true,
        children: vec![path_rect(
            0.0,
            0.0,
            50.0,
            100.0,
            Rgba::from_rgba8(255, 255, 255, 255),
        )],
        ..Group::default()
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, Rgba::from_rgb(0, 0, 255))],
        mask: Some(Arc::new(SoftMask {
            group: Arc::new(mask),
            mode: SoftMaskMode::Alpha,
            backdrop: None,
            transfer: None,
        })),
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Form"));
    assert!(text.contains("/SMask"));
    assert!(text.contains("/S /Alpha"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        assert!(any_group(&page.content.root, &|group| {
            group.mask.is_some()
        }));
        assert!(any_group(&page.content.root, &|group| {
            group
                .mask
                .as_ref()
                .is_some_and(|mask| mask.mode == SoftMaskMode::Alpha)
        }));
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let total = target.data().len() / 4;
        let blue = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
            .count();
        assert!(
            blue > total / 4 && blue < total * 3 / 4,
            "masked content should cover roughly half the page: {blue}/{total}"
        );
    }
}

#[test]
fn writes_luminosity_soft_mask_group() {
    let mask = Group {
        isolated: true,
        children: vec![
            path_rect(0.0, 0.0, 50.0, 100.0, Rgba::from_rgb(255, 255, 255)),
            path_rect(50.0, 0.0, 50.0, 100.0, Rgba::from_rgb(0, 0, 0)),
        ],
        ..Group::default()
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, Rgba::from_rgb(0, 0, 255))],
        mask: Some(Arc::new(SoftMask {
            group: Arc::new(mask),
            mode: SoftMaskMode::Luminosity,
            backdrop: None,
            transfer: None,
        })),
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Form"));
    assert!(text.contains("/SMask"));
    assert!(text.contains("/S /Luminosity"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        assert!(any_group(&page.content.root, &|group| {
            group
                .mask
                .as_ref()
                .is_some_and(|mask| mask.mode == SoftMaskMode::Luminosity)
        }));
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let total = target.data().len() / 4;
        let blue = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
            .count();
        assert!(
            blue > total / 4 && blue < total * 3 / 4,
            "luminosity mask should keep roughly half the page: {blue}/{total}"
        );
    }
}

#[test]
fn writes_luminosity_soft_mask_backdrop_and_transfer() {
    let mask = Group {
        isolated: true,
        children: vec![path_rect(0.0, 0.0, 50.0, 100.0, Rgba::from_rgb(0, 0, 0))],
        ..Group::default()
    };
    let invert = (0..=255).map(|value| 255 - value as u8).collect::<Vec<_>>();
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, Rgba::from_rgb(0, 0, 255))],
        mask: Some(Arc::new(SoftMask {
            group: Arc::new(mask),
            mode: SoftMaskMode::Luminosity,
            backdrop: Some(Rgba::WHITE),
            transfer: Some(invert.clone()),
        })),
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/S /Luminosity"), "{text}");
    assert!(text.contains("/BC [1 1 1]"), "{text}");
    assert!(text.contains("/TR "), "{text}");
    assert!(text.contains("/FunctionType 0"), "{text}");
    assert!(text.contains("/Size [256]"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mask = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::Group(group) => group.mask.clone(),
                _ => None,
            })
            .expect("soft mask");
        assert_eq!(mask.backdrop, Some(Rgba::WHITE));
        assert_eq!(mask.transfer.as_deref(), Some(invert.as_slice()));

        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let width = usize::from(target.width());
        let pixels = target.data().as_chunks::<4>().0;
        let mut left = 0;
        let mut right = 0;
        for (index, pixel) in pixels.iter().enumerate() {
            if pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0 {
                if index % width < width / 2 {
                    left += 1;
                } else {
                    right += 1;
                }
            }
        }
        assert!(
            left > pixels.len() / 4,
            "inverted white-backdrop mask should keep the black left half"
        );
        assert_eq!(
            right, 0,
            "inverted white-backdrop mask should hide the right half"
        );
    }
}

#[test]
fn writes_transformed_soft_mask_group() {
    let mask = Group {
        isolated: true,
        children: vec![path_rect(
            0.0,
            0.0,
            20.0,
            40.0,
            Rgba::from_rgba8(255, 255, 255, 255),
        )],
        ..Group::default()
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        transform: Matrix::translate(20.0, 20.0),
        children: vec![path_rect(0.0, 0.0, 40.0, 40.0, Rgba::from_rgb(0, 0, 255))],
        mask: Some(Arc::new(SoftMask {
            group: Arc::new(mask),
            mode: SoftMaskMode::Alpha,
            backdrop: None,
            transfer: None,
        })),
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let total = target.data().len() / 4;
        let blue = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
            .count();
        assert!(
            blue > 0 && blue < total / 4,
            "transformed mask should keep a small visible region: {blue}/{total}"
        );
    }
}

#[test]
fn writes_soft_mask_group_with_image() {
    let mask_image = plain_image(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(solid_png(1, 1, [255, 255, 255, 255])),
        1,
        1,
    ));
    let mask = Group {
        isolated: true,
        children: vec![Element::Image(ImageElement {
            image: mask_image,
            rect: Rect::new(0.0, 0.0, 100.0, 100.0),
            transform: Matrix::IDENTITY,
            alpha: 1.0,
        })],
        ..Group::default()
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, Rgba::from_rgb(0, 0, 255))],
        mask: Some(Arc::new(SoftMask {
            group: Arc::new(mask),
            mode: SoftMaskMode::Alpha,
            backdrop: None,
            transfer: None,
        })),
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Image"));
    assert!(text.contains("/SMask"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let total = target.data().len() / 4;
        let blue = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
            .count();
        assert!(
            blue > total * 3 / 4,
            "image-based mask should keep most of the page: {blue}/{total}"
        );
    }
}

fn pdf_text(pdf: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(pdf).into_owned();
    let mut rest = pdf;
    while let Some(start) = rest.windows(7).position(|window| window == b"stream\n") {
        let body = &rest[start + 7..];
        let Some(end) = body.windows(9).position(|window| window == b"endstream") else {
            break;
        };
        let mut decoded = String::new();
        if flate2::read::ZlibDecoder::new(&body[..end])
            .read_to_string(&mut decoded)
            .is_ok()
        {
            text.push_str(&decoded);
        }
        rest = &body[end + 9..];
    }
    text
}

#[test]
fn writes_empty_page() {
    let pdf = write_fixed(&fixed(scene()), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.starts_with("%PDF-1.7"));
    assert!(text.contains("/MediaBox [0 0 283.4646 283.4646]"));
    assert!(pdf.ends_with(b"%%EOF\n"));
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn writes_mask_as_soft_mask() {
    // A 2×2 image with a 4×4 fully black mask: even with mismatched sizes it must be resampled and written as an SMask.
    let image = masked_image(
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(2, 2, [200, 30, 30, 255])),
            2,
            2,
        ),
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(4, 4, [0, 0, 0, 255])),
            4,
            4,
        ),
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/SMask"), "missing SMask");
    assert!(text.contains("/DeviceGray"));
    let mut document = open_reader(pdf, None).expect("open");
    let page = document.load_page(0).expect("page");
    let image = first_image(&page).expect("image");
    // The mask is fully black, so every alpha reads back as 0.
    assert!(png_alphas(&image.encoded).iter().all(|alpha| *alpha == 0));
}

#[test]
fn masked_jpeg_is_passed_through_with_a_soft_mask() {
    let jpeg = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stamp.jpg"
    ))
    .expect("jpeg fixture");

    let image = masked_image(
        ImageAsset::new(ImageFormat::Jpeg, Arc::from(jpeg.clone()), 8, 8),
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(8, 8, [0, 0, 0, 255])),
            8,
            8,
        ),
    );
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let text = pdf_text(&write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf"));
    assert!(text.contains("/SMask"), "a masked JPEG must write an SMask");
    assert!(
        text.contains("/DCTDecode"),
        "a masked JPEG should keep its DCTDecode data"
    );

    let image = plain_image(ImageAsset::new(ImageFormat::Jpeg, Arc::from(jpeg), 8, 8));
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let text = pdf_text(&write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf"));
    assert!(
        text.contains("/DCTDecode"),
        "a JPEG without a mask should still be passed through"
    );
    assert!(!text.contains("/SMask"));
}

#[test]
fn keeps_raw_color_space_with_an_image_mask() {
    let image = masked_image(
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(2, 2, [0, 0, 0, 255])),
            2,
            2,
        )
        .with_color_space(ImageColorSpace::Cmyk)
        .with_raw_image(RawImage {
            samples: Arc::from(vec![0_u8; 2 * 2 * 4]),
            color_space: ImageColorSpace::Cmyk,
            bits_per_component: 8,
            decode: None,
        }),
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(2, 2, [255, 255, 255, 255])),
            2,
            2,
        ),
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ColorSpace /DeviceCMYK"), "{text}");
    assert!(text.contains("/SMask"), "{text}");
    assert!(
        !text.contains("/ColorSpace /DeviceRGB"),
        "a masked raw image should not be converted to RGB: {text}"
    );
}

#[test]
fn embeds_jpeg_with_icc_color_space() {
    let jpeg = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stamp.jpg"
    ))
    .expect("jpeg fixture");
    let profile = vec![0_u8, 1, 2, 3, 4, 5, 6, 7];
    let image = plain_image(
        ImageAsset::new(ImageFormat::Jpeg, Arc::from(jpeg), 8, 8).with_color_space(
            ImageColorSpace::Icc {
                profile: profile.clone(),
                components: 3,
            },
        ),
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Filter /DCTDecode"), "{text}");
    assert!(text.contains("/ColorSpace [/ICCBased"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let element = Element::Group(page.content.root);
        let image = find_image(&element).expect("image");
        match image.image.color_space.as_ref().expect("colour space") {
            ImageColorSpace::Icc {
                profile: retained,
                components,
            } => {
                assert_eq!(retained, &profile);
                assert_eq!(*components, 3);
            }
            other => panic!("unexpected colour space: {other:?}"),
        }
    }
}

#[test]
fn passes_through_adobe_cmyk_jpeg() {
    let jpeg = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/cmyk8.jpg"
    ))
    .expect("jpeg fixture");
    let image = plain_image(
        ImageAsset::new(ImageFormat::Jpeg, Arc::from(jpeg.clone()), 8, 8)
            .with_color_space(ImageColorSpace::Cmyk),
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Filter /DCTDecode"), "{text}");
    assert!(text.contains("/ColorSpace /DeviceCMYK"), "{text}");
    assert!(
        text.contains("/Decode [1 0 1 0 1 0 1 0]"),
        "Adobe-inverted CMYK JPEGs need an inverting Decode array: {text}"
    );
    assert!(!text.contains("/SMask"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let element = Element::Group(page.content.root);
        let image = find_image(&element).expect("image");
        assert_eq!(image.image.format, ImageFormat::Jpeg);
        assert_eq!(image.image.color_space, Some(ImageColorSpace::Cmyk));
        assert_eq!(&image.image.encoded[..], &jpeg[..]);
    }
}

#[test]
fn passes_through_jbig2_images() {
    // Minimal embedded JBIG2 stream: a 4x4 page-info segment, EndOfPage and
    // EndOfFile. The image itself is blank, which is enough to exercise the
    // passthrough path and its dictionary.
    let mut jbig2 = Vec::new();
    jbig2.extend_from_slice(&0_u32.to_be_bytes());
    jbig2.extend_from_slice(&[48, 0x00, 1]);
    jbig2.extend_from_slice(&19_u32.to_be_bytes());
    jbig2.extend_from_slice(&4_u32.to_be_bytes());
    jbig2.extend_from_slice(&4_u32.to_be_bytes());
    jbig2.extend_from_slice(&0_u32.to_be_bytes());
    jbig2.extend_from_slice(&0_u32.to_be_bytes());
    jbig2.push(0);
    jbig2.extend_from_slice(&0_u16.to_be_bytes());
    jbig2.extend_from_slice(&1_u32.to_be_bytes());
    jbig2.extend_from_slice(&[49, 0x00, 1]);
    jbig2.extend_from_slice(&0_u32.to_be_bytes());
    jbig2.extend_from_slice(&2_u32.to_be_bytes());
    jbig2.extend_from_slice(&[51, 0x00, 0]);
    jbig2.extend_from_slice(&0_u32.to_be_bytes());

    let image = plain_image(ImageAsset::new(
        ImageFormat::Jbig2,
        Arc::from(jbig2.clone()),
        4,
        4,
    ));
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Filter /JBIG2Decode"), "{text}");
    assert!(text.contains("/ColorSpace /DeviceGray"), "{text}");
    assert!(text.contains("/BitsPerComponent 1"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let element = Element::Group(page.content.root);
        let image = find_image(&element).expect("image");
        assert_eq!(image.image.format, ImageFormat::Jbig2);
        assert_eq!(&image.image.encoded[..], &jbig2[..]);
    }
}

#[test]
fn embeds_raw_ccitt_images_with_decode_parameters() {
    let raw = [
        0x26_u8, 0xa0, 0xbf, 0x2f, 0xff, 0xff, 0x1e, 0x00, 0x20, 0x02,
    ];
    let asset = ImageAsset::new(
        ImageFormat::Png,
        Arc::from(solid_png(16, 8, [255, 255, 255, 255])),
        16,
        8,
    )
    .with_ccitt(CcittImage {
        encoded: Arc::from(raw.as_slice()),
        columns: 16,
        rows: 8,
        k: -1,
        black_is_one: true,
        decode_inverted: false,
        end_of_line: false,
        encoded_byte_align: false,
        end_of_block: true,
        damaged_rows_before_error: 0,
    });
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(plain_image(asset))));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Filter /CCITTFaxDecode"), "{text}");
    assert!(
        text.contains("/K -1 /Columns 16 /Rows 8 /BlackIs1 true"),
        "{text}"
    );

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let image = find_image(&Element::Group(page.content.root))
            .map(|image| Arc::clone(&image.image))
            .expect("image");
        let ccitt = image.ccitt.as_ref().expect("raw CCITT data");
        assert_eq!(ccitt.encoded.as_ref(), raw);
        assert_eq!(ccitt.columns, 16);
        assert_eq!(ccitt.rows, 8);
        assert_eq!(ccitt.k, -1);
        assert!(ccitt.black_is_one);
        assert!(ccitt.end_of_block);
    }
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer
            .write_image_data(&rgba.repeat((width * height) as usize))
            .expect("png data");
    }
    bytes
}

fn masked_image(image: ImageAsset, mask: ImageAsset) -> Arc<ImageAsset> {
    let mut store = ResourceStore::new();
    let mask_id = store.add_image(mask);
    let mask = store.image(mask_id).cloned().expect("mask");
    let image_id = store.add_image(image.with_mask(mask));
    store.image(image_id).cloned().expect("image")
}

fn plain_image(image: ImageAsset) -> Arc<ImageAsset> {
    let mut store = ResourceStore::new();
    let id = store.add_image(image);
    store.image(id).cloned().expect("image")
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

fn image_element(image: Arc<ImageAsset>) -> ImageElement {
    ImageElement {
        image,
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::IDENTITY,
        alpha: 1.0,
    }
}

#[cfg(feature = "lopdf-pdf")]
fn first_image(page: &Page) -> Option<Arc<ImageAsset>> {
    fn walk(elements: &[Element]) -> Option<Arc<ImageAsset>> {
        for element in elements {
            match element {
                Element::Image(image) => return Some(Arc::clone(&image.image)),
                Element::Group(group) => {
                    if let Some(image) = walk(&group.children) {
                        return Some(image);
                    }
                }
                _ => {}
            }
        }
        None
    }
    walk(&page.content.root.children)
}

#[cfg(feature = "lopdf-pdf")]
fn png_alphas(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().expect("png info");
    let mut buffer = vec![0; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buffer).expect("png frame");
    assert_eq!(
        info.color_type,
        png::ColorType::Rgba,
        "the read-back image should be RGBA"
    );
    buffer[..info.buffer_size()]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| pixel[3])
        .collect()
}

#[test]
fn writes_path_commands() {
    let mut scene = scene();
    rect_path(&mut scene);
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("10 10 m"));
    assert!(text.contains("90 90 l"));
    assert!(text.contains("1 0 0 rg"));
    assert!(text.contains("f\n"));
}

#[test]
fn applies_path_element_transform() {
    let mut scene = scene();
    rect_path(&mut scene);
    let Some(Element::Path(path)) = scene.root.children.last_mut() else {
        panic!("expected a path element");
    };
    path.transform = Matrix::new(2.0, 0.0, 0.0, 2.0, 3.0, 4.0);
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("2 0 0 2 3 4 cm"));
    assert!(text.contains("10 10 m"));
}

#[test]
fn writes_image_xobject() {
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer
            .write_image_data(&[
                0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
            ])
            .expect("png data");
        writer.finish().expect("png finish");
    }
    let mut scene = scene();
    scene.root.children.push(Element::Image(ImageElement {
        image: Arc::new(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes),
            2,
            2,
        )),
        rect: Rect::new(0.0, 0.0, 2.0, 2.0),
        transform: Matrix::IDENTITY,
        alpha: 1.0,
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/XObject"));
    assert!(text.contains("/Im1"));
    assert!(text.contains("/Im1 Do"));
}

#[test]
fn writes_masked_l16_jpeg_images_after_decoding() {
    let image = ImageAsset::new(
        ImageFormat::Jpeg,
        Arc::from(include_bytes!("fixtures/gray12.jpg").to_vec()),
        8,
        8,
    );
    let mask = ImageAsset::new(
        ImageFormat::Png,
        Arc::from(solid_png(8, 8, [0, 0, 0, 255])),
        8,
        8,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Image(image_element(masked_image(image, mask))));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Image"), "{text}");
    assert!(text.contains("/FlateDecode"), "{text}");
    assert!(text.contains("/SMask"), "{text}");
    assert!(!text.contains("/DCTDecode"), "{text}");
}

#[test]
fn writes_tiff_image_xobject() {
    let mut tiff_bytes = Vec::new();
    {
        let mut encoder =
            tiff::encoder::TiffEncoder::new(Cursor::new(&mut tiff_bytes)).expect("tiff encoder");
        encoder
            .write_image::<tiff::encoder::colortype::RGBA8>(2, 2, &[0, 0, 255, 255].repeat(4))
            .expect("tiff data");
    }
    let image = plain_image(ImageAsset::new(
        ImageFormat::Tiff,
        Arc::from(tiff_bytes),
        2,
        2,
    ));
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Im1"));
    assert!(text.contains("/Filter /FlateDecode"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(
            chunks
                .iter()
                .any(|pixel| pixel[0] < 80 && pixel[1] < 80 && pixel[2] > 200 && pixel[3] > 0),
            "decoded TIFF pixels should render"
        );
    }
}

#[test]
fn applies_image_effects_before_embedding() {
    let image = plain_image(
        ImageAsset::new(
            ImageFormat::Png,
            Arc::from(solid_png(2, 2, [255, 0, 0, 255])),
            2,
            2,
        )
        .with_effects(vec![ImageEffect::Grayscale]),
    );
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Im1"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(
            chunks
                .iter()
                .any(|pixel| (30..120).contains(&pixel[0]) && pixel[3] > 0),
            "red pixels should become mid grey after the grayscale effect"
        );
        assert!(
            chunks
                .iter()
                .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2]),
            "the grayscale effect should be applied to every image pixel"
        );
    }
}

#[test]
fn applies_image_effects_to_jpeg_and_disables_passthrough() {
    let jpeg = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stamp.jpg"
    ))
    .expect("jpeg fixture");
    let image = plain_image(
        ImageAsset::new(ImageFormat::Jpeg, Arc::from(jpeg), 8, 8)
            .with_effects(vec![ImageEffect::Grayscale]),
    );
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(!text.contains("/DCTDecode"));
    assert!(text.contains("/FlateDecode"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(
            chunks
                .iter()
                .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2]),
            "the grayscale effect should survive the JPEG decode path"
        );
    }
}

#[test]
fn applies_image_effects_to_jpeg2000() {
    let data = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/tiny.j2k"
    ))
    .expect("jpeg2000 fixture");
    let image = plain_image(
        ImageAsset::new(ImageFormat::Jpeg2000, Arc::from(data), 3, 5).with_effects(vec![
            ImageEffect::Duotone {
                dark: Rgba::from_rgb(255, 0, 0),
                light: Rgba::from_rgb(255, 255, 0),
            },
        ]),
    );
    let mut content = scene();
    content
        .root
        .children
        .push(Element::Image(image_element(image)));
    let pdf = write_fixed(&fixed(content), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(!text.contains("/JPXDecode"));
    assert!(text.contains("/FlateDecode"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(
            chunks
                .iter()
                .any(|pixel| pixel[0] > 200 && pixel[2] < 30 && pixel[3] > 0),
            "the duotone effect should colour the decoded JPEG 2000 image"
        );
    }
}

#[test]
fn writes_linear_shading() {
    let mut scene = scene();
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::LinearGradient(LinearGradient {
            start: Point::new(10.0, 50.0),
            end: Point::new(90.0, 50.0),
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Pad,
            extend_start: true,
            extend_end: true,
        })),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 2"));
    assert!(text.contains("/FunctionType 2"));
    assert!(text.contains(" sh\n"));
}

#[test]
fn writes_device_source_colors_in_annotations_gradients_and_meshes() {
    let mut scene = scene();
    scene
        .root
        .children
        .push(Element::Annotation(AnnotationElement {
            info: AnnotationInfo {
                page: Some(0),
                subtype: "Square".to_owned(),
                rect: Rect::new(10.0, 10.0, 20.0, 10.0),
                color: Some(
                    Rgba::from_rgb(183, 137, 91)
                        .with_source(ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1])),
                ),
                flags: 4,
                ..AnnotationInfo::default()
            },
            appearance: Group::default(),
            parameters: Vec::new(),
        }));
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::LinearGradient(LinearGradient {
            start: Point::new(10.0, 50.0),
            end: Point::new(90.0, 50.0),
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(183, 137, 91)
                        .with_source(ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1])),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 0)
                        .with_source(ColorSource::Cmyk([0.0, 0.0, 0.0, 1.0])),
                },
            ],
            extend: GradientExtend::Pad,
            extend_start: true,
            extend_end: true,
        })),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let mesh = test_mesh(
        vec![
            mesh_point(
                0.0,
                0.0,
                Rgba::from_rgb(183, 137, 91).with_source(ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1])),
            ),
            mesh_point(
                100.0,
                0.0,
                Rgba::from_rgb(0, 0, 0).with_source(ColorSource::Cmyk([0.0, 0.0, 0.0, 1.0])),
            ),
            mesh_point(
                0.0,
                100.0,
                Rgba::from_rgb(255, 0, 0).with_source(ColorSource::Cmyk([0.0, 1.0, 1.0, 0.0])),
            ),
        ],
        None,
        None,
        false,
    );
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/C [0.2 0.4 0.6 0.1]"), "{text}");
    assert!(
        text.contains("/ColorSpace /DeviceCMYK /Coords"),
        "gradient shading should use DeviceCMYK: {text}"
    );
    assert!(
        text.contains("/ColorSpace /DeviceCMYK /BitsPerCoordinate 32"),
        "mesh shading should use DeviceCMYK: {text}"
    );
    assert!(text.contains("/C0 [0.2 0.4 0.6 0.1]"), "{text}");
}

#[test]
fn writes_icc_and_spot_source_colors_in_gradients_and_meshes() {
    let icc = ColorSourceSpace::Icc {
        profile: vec![0_u8; 32],
        components: 3,
    };
    let icc_color = |values: [f32; 3]| {
        Rgba::from_rgb(183, 137, 91).with_source(ColorSource::ColorSpace {
            values: values.to_vec(),
            space: icc.clone(),
        })
    };
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    path.close();
    let mut gradient_scene = scene();
    gradient_scene
        .root
        .children
        .push(Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::LinearGradient(LinearGradient {
                start: Point::new(10.0, 50.0),
                end: Point::new(90.0, 50.0),
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        color: icc_color([0.2, 0.4, 0.6]),
                    },
                    GradientStop {
                        offset: 1.0,
                        color: icc_color([0.1, 0.2, 0.3]),
                    },
                ],
                extend: GradientExtend::Pad,
                extend_start: true,
                extend_end: true,
            })),
            stroke: None,
            rule: FillRule::NonZero,
        }));
    let pdf = write_fixed(&fixed(gradient_scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ColorSpace [/ICCBased"), "{text}");
    assert!(text.contains("/C0 [0.2 0.4 0.6]"), "{text}");

    let separation = ColorSourceSpace::Separation {
        name: "Spot".to_owned(),
        alternate: Box::new(ColorSourceSpace::Cmyk),
        tint: SampledTint {
            grid: vec![2],
            outputs: 4,
            samples: vec![0, 0, 0, 0, 65535, 65535, 65535, 65535],
        },
    };
    let spot_color = |value: f32| {
        Rgba::from_rgb(255, 0, 0).with_source(ColorSource::ColorSpace {
            values: vec![value],
            space: separation.clone(),
        })
    };
    let mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, spot_color(0.0)),
            mesh_point(100.0, 0.0, spot_color(0.5)),
            mesh_point(0.0, 100.0, spot_color(1.0)),
        ],
        None,
        None,
        false,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(
        text.contains("/ColorSpace [/Separation /Spot /DeviceCMYK"),
        "{text}"
    );
    assert!(text.contains("/ShadingType 4"), "{text}");
}

#[test]
fn writes_group_opacity() {
    let mut scene = scene();
    let mut inner = Group::new(Matrix::IDENTITY);
    inner.opacity = 0.5;
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    inner.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    scene.root.children.push(Element::Group(inner));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ExtGState"));
    assert!(text.contains(" gs\n"));
}

#[test]
fn writes_group_opacity_as_transparency_layer() {
    let mut scene = scene();
    scene
        .root
        .children
        .push(path_rect(0.0, 0.0, 100.0, 100.0, Rgba::from_rgb(255, 0, 0)));
    let mut inner = Group::new(Matrix::IDENTITY);
    inner.opacity = 0.5;
    inner
        .children
        .push(path_rect(10.0, 10.0, 50.0, 50.0, Rgba::from_rgb(0, 0, 255)));
    inner
        .children
        .push(path_rect(30.0, 30.0, 50.0, 50.0, Rgba::from_rgb(0, 0, 255)));
    scene.root.children.push(Element::Group(inner));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Form"), "{text}");
    assert!(text.contains("/Group << /S /Transparency"), "{text}");
    assert!(text.contains("/ca 0.5"), "{text}");
    assert!(!text.contains("/ca 0.25"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y * width + x) * 4;
            let data = target.data();
            [
                data[index],
                data[index + 1],
                data[index + 2],
                data[index + 3],
            ]
        };
        let background = pixel(5.0, 5.0);
        assert!(
            background[0] > 240 && background[1] < 20 && background[2] < 20,
            "background should be red: {background:?}"
        );
        let single = pixel(20.0, 20.0);
        let overlap = pixel(45.0, 45.0);
        for color in [single, overlap] {
            assert!(
                (100..=160).contains(&color[0])
                    && color[1] < 20
                    && (100..=160).contains(&color[2])
                    && color[3] > 200,
                "group opacity should blend blue over red once: {color:?}"
            );
        }
    }
}

#[test]
fn writes_metadata_and_outlines() {
    let mut document = fixed(scene());
    document.pages.push(document.pages[0].clone());
    document.metadata = Metadata {
        title: Some("Test".to_owned()),
        author: Some("OFDBox".to_owned()),
        ..Metadata::default()
    };
    document.outline.push(ofdbox_folio_ir::OutlineItem {
        title: "First".to_owned(),
        destination: ofdbox_folio_ir::Destination {
            page: 0,
            point: Point::new(0.0, 0.0),
        },
        children: Vec::new(),
    });
    document.outline.push(ofdbox_folio_ir::OutlineItem {
        title: "Second".to_owned(),
        destination: ofdbox_folio_ir::Destination {
            page: 1,
            point: Point::new(0.0, 0.0),
        },
        children: Vec::new(),
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Info"));
    assert!(text.contains("/Title (Test)"));
    assert!(text.contains("/Outlines"));
    assert!(text.contains("/PageMode /UseOutlines"));
    assert!(text.contains("/Title (First)"));
    assert_eq!(text.matches("/Dest [").count(), 2);

    let reader = open_reader(pdf, None).expect("read");
    let outline = &reader.info().outline;
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0].title, "First");
    assert_eq!(outline[0].destination.page, 0);
    assert_eq!(outline[1].title, "Second");
    assert_eq!(outline[1].destination.page, 1);
}

#[test]
fn keeps_nested_outline_with_coordinates() {
    let mut document = fixed(scene());
    document.pages.push(page(scene()));
    document.pages.push(page(scene()));
    document.outline.push(ofdbox_folio_ir::OutlineItem {
        title: "第一章".to_owned(),
        destination: ofdbox_folio_ir::Destination {
            page: 0,
            point: Point::new(0.0, 0.0),
        },
        children: vec![ofdbox_folio_ir::OutlineItem {
            title: "1.1 节".to_owned(),
            destination: ofdbox_folio_ir::Destination {
                page: 2,
                point: Point::new(12.5, 34.0),
            },
            children: Vec::new(),
        }],
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let reader = open_reader(pdf, None).expect("read");
    let outline = &reader.info().outline;
    assert_eq!(outline.len(), 1, "outline: {outline:?}");
    assert_eq!(outline[0].title, "第一章");
    assert_eq!(outline[0].children.len(), 1);
    let child = &outline[0].children[0];
    assert_eq!(child.title, "1.1 节");
    assert_eq!(child.destination.page, 2);
    // PDF coordinates are in points, so the round trip is compared at 0.01 mm precision.
    assert!(
        (child.destination.point.x - 12.5).abs() < 0.01,
        "x = {}",
        child.destination.point.x
    );
    assert!(
        (child.destination.point.y - 34.0).abs() < 0.01,
        "y = {}",
        child.destination.point.y
    );
}

#[test]
fn backend_writes_single_page() {
    let pdf = PdfBackend::new().render(&scene()).expect("pdf");
    assert!(pdf.starts_with(b"%PDF-1.7"));
}

#[test]
fn generated_page_reads_back() {
    let mut scene = scene();
    rect_path(&mut scene);
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    assert!(probe(&pdf));
    let mut document = open_reader(pdf, None).expect("open");
    assert_eq!(document.info().page_count, 1);
    let info = document.page_info(0).expect("info");
    assert!((info.crop_box.width - 100.0).abs() < 0.01);
    assert!((info.crop_box.height - 100.0).abs() < 0.01);
    assert_eq!(info.rotation, Rotation::None);
    let page = document.load_page(0).expect("page");
    assert!(!page.content.root.children.is_empty());
}

#[test]
fn writes_page_templates_into_page_content() {
    let mut background = scene();
    rect_path(&mut background);
    let template = Arc::new(TemplateLayer {
        id: TemplateId::new(1),
        name: Some("Background".to_owned()),
        z_order: TemplateZOrder::Background,
        scene: background,
    });
    let mut content = scene();
    rect_path(&mut content);
    let mut page = page(content);
    page.templates.push(Arc::clone(&template));
    let mut document = FixedDocument::default();
    document.pages.push(page);
    document.templates.push(template);

    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let mut reader = open_reader(pdf, None).expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(count_paths(&page.content.root), 2);
}

#[test]
fn writes_link_annotations() {
    let mut first = page(scene());
    first.links.push(LinkArea {
        rect: Rect::new(10.0, 20.0, 30.0, 15.0),
        target: LinkTarget::Uri("https://example.com/a?b=1".to_owned()),
    });
    first.links.push(LinkArea {
        rect: Rect::new(50.0, 20.0, 10.0, 10.0),
        target: LinkTarget::Page(1),
    });
    let mut document = FixedDocument::default();
    document.pages.push(first);
    document.pages.push(page(scene()));

    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Subtype /Link"));
    assert!(text.contains("/URI (https://example.com/a?b=1)"));
    assert!(text.contains("/Dest ["));

    #[cfg(feature = "hayro-syntax")]
    {
        let mut reader =
            ofdbox_folio_pdf::hayro::HayroPdfDocument::open_bytes_with_fonts_and_password(
                pdf, None, None,
            )
            .expect("open");
        assert_eq!(reader.info().page_count, 2);
        let page = reader.load_page(0).expect("page");
        assert_eq!(page.links.len(), 2);
        assert_eq!(
            page.links[0].target,
            LinkTarget::Uri("https://example.com/a?b=1".to_owned())
        );
        assert_eq!(page.links[1].target, LinkTarget::Page(1));
        assert!((page.links[0].rect.x - 10.0).abs() < 0.01);
        assert!((page.links[0].rect.y - 20.0).abs() < 0.01);
        assert!((page.links[0].rect.width - 30.0).abs() < 0.01);
        assert!((page.links[0].rect.height - 15.0).abs() < 0.01);
    }
}

#[cfg(windows)]
fn text_page() -> Option<Page> {
    let bytes = std::fs::read("C:/Windows/Fonts/arial.ttf").ok()?;
    let face = ttf_parser::Face::parse(&bytes, 0).ok()?;
    let glyph = face.glyph_index('A')?;
    let font = Arc::new(FontAsset::new(Arc::from(bytes), 0).with_family("Arial"));
    let run = Arc::new(GlyphRun::new(
        "A".to_owned(),
        vec![Glyph {
            id: u32::from(glyph.0),
            x: 0.0,
            y: 0.0,
            advance: 10.0,
        }],
        vec![Cluster {
            text_start: 0,
            text_end: 1,
            glyph_start: 0,
            glyph_end: 1,
        }],
    ));
    let mut scene = scene();
    scene.root.children.push(Element::Text(TextElement {
        font,
        font_size: 10.0,
        transform: Matrix::IDENTITY,
        run,
        fill: Some(Paint::Color(Rgba::BLACK)),
        stroke: None,
    }));
    Some(page(scene))
}

#[cfg(windows)]
#[test]
fn embeds_and_reads_text() {
    let Some(page) = text_page() else {
        return;
    };
    let mut document = FixedDocument::default();
    document.pages.push(page);
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Type0"));
    assert!(text.contains(" Tj\n"));
    assert!(text.contains("/ToUnicode"));

    let mut reader = open_reader(pdf, None).expect("read");
    let page = reader.load_page(0).expect("page");
    assert!(page.text.plain_text().contains('A'));
}

#[cfg(windows)]
#[test]
fn outlines_filled_and_stroked_text_with_both_paints() {
    let Some(mut page) = text_page() else {
        return;
    };
    let Some(Element::Text(text)) = page.content.root.children.last_mut() else {
        panic!("expected the text element");
    };
    text.fill = Some(Paint::Color(Rgba::new(0, 255, 0, 255)));
    text.stroke = Some(ofdbox_folio_ir::StrokePaint {
        paint: Paint::Color(Rgba::BLACK),
        style: ofdbox_folio_ir::StrokeStyle {
            width: 0.5,
            ..Default::default()
        },
    });
    let mut document = FixedDocument::default();
    document.pages.push(page);
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let content = pdf_text(&pdf);
    assert!(content.contains("0 1 0 rg"));
    assert!(content.contains("0 0 0 RG"));
    assert!(content.contains("\nf\n"));
    assert!(content.contains("\nS\n"));
}

#[test]
fn reads_gradient_shading() {
    let mut scene = scene();
    let mut path = Path::new();
    path.move_to(Point::new(10.0, 10.0));
    path.line_to(Point::new(90.0, 10.0));
    path.line_to(Point::new(90.0, 90.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::LinearGradient(LinearGradient {
            start: Point::new(10.0, 50.0),
            end: Point::new(90.0, 50.0),
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Pad,
            extend_start: true,
            extend_end: true,
        })),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let mut document = open_reader(pdf, None).expect("open");
    let page = document.load_page(0).expect("page");

    fn find_gradient(group: &Group) -> Option<Paint> {
        for child in &group.children {
            match child {
                Element::Group(group) => {
                    if let Some(paint) = find_gradient(group) {
                        return Some(paint);
                    }
                }
                Element::Path(path) => {
                    if let Some(paint @ Paint::LinearGradient(_)) = &path.fill {
                        return Some(paint.clone());
                    }
                }
                _ => {}
            }
        }
        None
    }

    let Some(Paint::LinearGradient(gradient)) = find_gradient(&page.content.root) else {
        panic!("gradient shading should be read back");
    };
    assert_eq!(gradient.start, Point::new(10.0, 50.0));
    assert_eq!(gradient.end, Point::new(90.0, 50.0));
    assert!(gradient.stops.len() >= 2);
    assert!(gradient.stops[0].color.r > 240);
    assert!(gradient.stops[0].color.b < 20);
    let last = gradient.stops.last().expect("last stop");
    assert!(last.color.b > 240);
    assert!(last.color.r < 20);
}

#[test]
fn writes_repeating_radial_shading_with_parameterization() {
    let mut scene = scene();
    let mut path = Path::new();
    path.move_to(Point::new(0.0, 0.0));
    path.line_to(Point::new(66.0, 0.0));
    path.line_to(Point::new(66.0, 58.0));
    path.line_to(Point::new(0.0, 58.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::RadialGradient(RadialGradient {
            start_center: Point::new(20.0, 29.0),
            start_radius: 8.0,
            end_center: Point::new(33.0, 29.0),
            end_radius: 12.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 255, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Repeat,
            extend_start: false,
            extend_end: true,
            eccentricity: 0.5,
            angle: 0.0,
            shading: Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 4.0,
                color_frequency: 13.0 / 3.0,
            }),
        })),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 3"));
    assert!(text.contains("/FunctionType 4"));
    assert!(text.contains("/Domain [0 1]"));
    assert!(text.contains("/Extend [false false]"));
    assert!(text.contains("4.3333 mul dup floor sub"));
    assert!(text.contains("1 0 0 0.866"));
}

#[test]
fn writes_repeating_radial_cmyk_shading() {
    let mut scene = scene();
    let mut path = Path::new();
    path.move_to(Point::new(0.0, 0.0));
    path.line_to(Point::new(66.0, 0.0));
    path.line_to(Point::new(66.0, 58.0));
    path.line_to(Point::new(0.0, 58.0));
    path.close();
    scene.root.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::RadialGradient(RadialGradient {
            start_center: Point::new(20.0, 29.0),
            start_radius: 8.0,
            end_center: Point::new(33.0, 29.0),
            end_radius: 12.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(183, 137, 91)
                        .with_source(ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1])),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 0)
                        .with_source(ColorSource::Cmyk([0.0, 0.0, 0.0, 1.0])),
                },
            ],
            extend: GradientExtend::Repeat,
            extend_start: false,
            extend_end: true,
            eccentricity: 0.0,
            angle: 0.0,
            shading: Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 4.0,
                color_frequency: 2.0,
            }),
        })),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 3"), "{text}");
    assert!(text.contains("/ColorSpace /DeviceCMYK"), "{text}");
    assert!(text.contains("/FunctionType 4"), "{text}");
    assert!(text.contains("0.2"), "{text}");
    assert!(text.contains("0.6"), "{text}");
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn reads_shading_pattern_fill() {
    use lopdf::{Document as SourceDocument, Object, Stream, dictionary};

    let mut source = SourceDocument::with_version("1.7");
    let pages_id = source.new_object_id();
    let function_id = source.add_object(dictionary! {
        "FunctionType" => Object::Integer(2),
        "Domain" => Object::Array(vec![Object::Integer(0), Object::Integer(1)]),
        "C0" => Object::Array(vec![Object::Integer(1), Object::Integer(0), Object::Integer(0)]),
        "C1" => Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(1)]),
        "N" => Object::Integer(1),
    });
    let shading_id = source.add_object(dictionary! {
        "ShadingType" => Object::Integer(2),
        "ColorSpace" => Object::Name(b"DeviceRGB".to_vec()),
        "Coords" => Object::Array(vec![
            Object::Integer(10),
            Object::Integer(10),
            Object::Integer(90),
            Object::Integer(10),
        ]),
        "Extend" => Object::Array(vec![Object::Boolean(true), Object::Boolean(true)]),
        "Function" => Object::Reference(function_id),
    });
    let pattern_id = source.add_object(dictionary! {
        "PatternType" => Object::Integer(2),
        "Shading" => Object::Reference(shading_id),
    });
    let resources = dictionary! {
        "Pattern" => dictionary! {
            "P1" => Object::Reference(pattern_id),
        },
    };
    let content_id = source.add_object(Stream::new(
        dictionary! {},
        b"q /Pattern cs /P1 scn 10 10 80 80 re f Q".to_vec(),
    ));
    let page_id = source.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => Object::Reference(pages_id),
        "MediaBox" => Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(100),
            Object::Integer(100),
        ]),
        "Resources" => Object::Dictionary(resources),
        "Contents" => Object::Reference(content_id),
    });
    source.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }),
    );
    let catalog_id = source.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => Object::Reference(pages_id),
    });
    source.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    source.save_to(&mut bytes).expect("save");

    let mut document = open_reader(bytes, None).expect("open");
    let page = document.load_page(0).expect("page");

    fn find_gradient(group: &Group) -> Option<Paint> {
        for child in &group.children {
            match child {
                Element::Group(group) => {
                    if let Some(paint) = find_gradient(group) {
                        return Some(paint);
                    }
                }
                Element::Path(path) => {
                    if let Some(paint @ Paint::LinearGradient(_)) = &path.fill {
                        return Some(paint.clone());
                    }
                }
                _ => {}
            }
        }
        None
    }

    let Some(Paint::LinearGradient(gradient)) = find_gradient(&page.content.root) else {
        panic!("shading pattern should be read as a gradient fill");
    };
    assert_eq!(gradient.start, Point::new(10.0, 10.0));
    assert_eq!(gradient.end, Point::new(90.0, 10.0));
    assert!(gradient.stops[0].color.r > 240);
    assert!(gradient.stops.last().expect("last").color.b > 240);
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn reads_inline_image() {
    use lopdf::{Document as SourceDocument, Object, Stream, dictionary};

    let mut source = SourceDocument::with_version("1.7");
    let pages_id = source.new_object_id();
    let resources = dictionary! {};
    let content_id = source.add_object(Stream::new(
        dictionary! {},
        b"q 10 0 0 10 20 20 cm BI /W 1 /H 1 /CS /RGB /BPC 8 ID \xff\x00\x00\nEI Q".to_vec(),
    ));
    let page_id = source.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => Object::Reference(pages_id),
        "MediaBox" => Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(100),
            Object::Integer(100),
        ]),
        "Resources" => Object::Dictionary(resources),
        "Contents" => Object::Reference(content_id),
    });
    source.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }),
    );
    let catalog_id = source.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => Object::Reference(pages_id),
    });
    source.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    source.save_to(&mut bytes).expect("save");

    let mut document = open_reader(bytes, None).expect("open");
    let page = document.load_page(0).expect("page");

    fn find_image(group: &Group) -> Option<&ImageElement> {
        for child in &group.children {
            match child {
                Element::Group(group) => {
                    if let Some(image) = find_image(group) {
                        return Some(image);
                    }
                }
                Element::Image(image) => return Some(image),
                _ => {}
            }
        }
        None
    }

    let image = find_image(&page.content.root).expect("inline image should be read");
    assert_eq!(image.image.pixel_width, 1);
    assert_eq!(image.image.pixel_height, 1);
    assert_eq!(image.image.format, ImageFormat::Png);

    let decoder = png::Decoder::new(std::io::Cursor::new(image.image.encoded.to_vec()));
    let mut reader = decoder.read_info().expect("png info");
    let mut buffer = vec![0; reader.output_buffer_size().expect("buffer size")];
    let info = reader.next_frame(&mut buffer).expect("png frame");
    assert_eq!(info.width, 1);
    assert_eq!(info.height, 1);
    assert_eq!(&buffer[..4], &[255, 0, 0, 255]);
}

#[test]
fn reads_attachments() {
    use lopdf::{Document as SourceDocument, Object, Stream, dictionary};

    let mut source = SourceDocument::with_version("1.7");
    let pages_id = source.new_object_id();
    let stream_id = source.add_object(Stream::new(
        dictionary! {
            "Type" => "EmbeddedFile",
            "Subtype" => Object::Name(b"text/plain".to_vec()),
        },
        b"hello".to_vec(),
    ));
    let filespec_id = source.add_object(dictionary! {
        "Type" => "Filespec",
        "F" => Object::String(b"readme.txt".to_vec(), lopdf::StringFormat::Literal),
        "UF" => Object::String(b"readme.txt".to_vec(), lopdf::StringFormat::Literal),
        "EF" => dictionary! { "F" => Object::Reference(stream_id) },
    });
    let names = dictionary! {
        "EmbeddedFiles" => dictionary! {
            "Names" => Object::Array(vec![
                Object::String(b"readme.txt".to_vec(), lopdf::StringFormat::Literal),
                Object::Reference(filespec_id),
            ]),
        },
    };
    let content_id = source.add_object(Stream::new(dictionary! {}, b"".to_vec()));
    let page_id = source.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => Object::Reference(pages_id),
        "MediaBox" => Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(100),
            Object::Integer(100),
        ]),
        "Contents" => Object::Reference(content_id),
    });
    source.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(vec![Object::Reference(page_id)]),
            "Count" => Object::Integer(1),
        }),
    );
    let catalog_id = source.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => Object::Reference(pages_id),
        "Names" => Object::Dictionary(names),
    });
    source.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    source.save_to(&mut bytes).expect("save");

    let mut reader = open_reader(bytes, None).expect("open");
    let attachments = reader.info().attachments.clone();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].name, "readme.txt");
    assert_eq!(attachments[0].format.as_deref(), Some("text/plain"));
    assert_eq!(attachments[0].size, 5);
    let data = reader
        .load_attachment(attachments[0].id)
        .expect("attachment");
    assert_eq!(&data[..], b"hello");
}

#[test]
fn writes_metadata_dates_language_and_page_labels() {
    let created = DateTime {
        year: 2026,
        month: 1,
        day: 2,
        hour: 3,
        minute: 4,
        second: 5,
        utc_offset_minutes: 480,
    };
    let modified = DateTime {
        year: 2026,
        month: 2,
        day: 3,
        hour: 4,
        minute: 5,
        second: 6,
        utc_offset_minutes: -300,
    };
    let mut document = FixedDocument::default();
    document.metadata.created = Some(created);
    document.metadata.modified = Some(modified);
    document.metadata.language = Some("zh-CN".to_owned());
    for label in [Some("Cover"), Some("i"), None] {
        let mut page = page(scene());
        page.info.label = label.map(str::to_owned);
        document.pages.push(page);
    }
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(
        text.contains("/CreationDate (D:20260102030405+08'00')"),
        "{text}"
    );
    assert!(
        text.contains("/ModDate (D:20260203040506-05'00')"),
        "{text}"
    );
    assert!(text.contains("/Lang (zh-CN)"), "{text}");
    assert!(text.contains("/PageLabels"), "{text}");
    assert!(text.contains("/P (Cover)"), "{text}");
    assert!(text.contains("/P (i)"), "{text}");
    assert!(text.contains("/S /D /St 3"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let reader = open_reader(pdf, None).expect("open");
        let metadata = &reader.info().metadata;
        assert_eq!(metadata.created, Some(created));
        assert_eq!(metadata.modified, Some(modified));
        assert_eq!(metadata.language.as_deref(), Some("zh-CN"));
        assert_eq!(
            reader.page_info(0).expect("page 0 label").label.as_deref(),
            Some("Cover")
        );
        assert_eq!(
            reader.page_info(1).expect("page 1 label").label.as_deref(),
            Some("i")
        );
        assert_eq!(
            reader.page_info(2).expect("page 2 label").label.as_deref(),
            Some("3")
        );
    }
}

#[test]
fn writes_attachments() {
    let created = DateTime {
        year: 2026,
        month: 1,
        day: 1,
        hour: 12,
        minute: 0,
        second: 0,
        utc_offset_minutes: 480,
    };
    let mut document = fixed(scene());
    document.attachments.push(Attachment {
        info: AttachmentInfo {
            id: AttachmentId::new(1),
            name: "说明.txt".to_owned(),
            format: Some("text/plain".to_owned()),
            size: 5,
            created: Some(created),
        },
        bytes: Arc::from(&b"hello"[..]),
    });
    document.attachments.push(Attachment {
        info: AttachmentInfo {
            id: AttachmentId::new(2),
            name: "notes.bin".to_owned(),
            format: None,
            size: 3,
            created: None,
        },
        bytes: Arc::from(&b"abc"[..]),
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/EmbeddedFiles"));
    assert!(text.contains("/Type /EmbeddedFile"));
    assert!(text.contains("/Type /Filespec"));

    let mut reader = open_reader(pdf, None).expect("open");
    let attachments = reader.info().attachments.clone();
    assert_eq!(attachments.len(), 2, "attachments: {attachments:?}");
    let unicode = attachments
        .iter()
        .find(|attachment| attachment.name == "说明.txt")
        .expect("unicode attachment");
    assert_eq!(unicode.format.as_deref(), Some("text/plain"));
    assert_eq!(unicode.size, 5);
    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    assert_eq!(unicode.created, Some(created));
    assert_eq!(
        &reader.load_attachment(unicode.id).expect("unicode")[..],
        b"hello"
    );
    let binary = attachments
        .iter()
        .find(|attachment| attachment.name == "notes.bin")
        .expect("binary attachment");
    assert_eq!(binary.format.as_deref(), Some("bin"));
    assert_eq!(binary.size, 3);
    assert_eq!(binary.created, None);
    assert_eq!(
        &reader.load_attachment(binary.id).expect("binary")[..],
        b"abc"
    );
}

#[test]
fn opens_encrypted_pdf_with_password() {
    use ofdbox_folio_pdf::PdfError;

    let bytes = include_bytes!("fixtures/encrypted_user.pdf").to_vec();
    let error = open_reader(bytes.clone(), None)
        .err()
        .expect("password should be required");
    assert!(matches!(error, PdfError::PasswordRequired));

    let error = open_reader(bytes.clone(), Some("wrong"))
        .err()
        .expect("wrong password should fail");
    assert!(matches!(error, PdfError::PasswordIncorrect));

    let mut document = open_reader(bytes, Some("user")).expect("open");
    assert_eq!(document.info().page_count, 1);
    let page = document.load_page(0).expect("page");
    assert!(!page.content.root.children.is_empty());
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn fills_acroform_text_and_button_fields() {
    use lopdf::{Dictionary, Document, Object, Stream, StringFormat, dictionary};

    fn acroform_pdf() -> Vec<u8> {
        let mut document = Document::with_version("1.7");
        let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
        let field_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Tx",
            "T" => Object::String(b"name".to_vec(), StringFormat::Literal),
            "V" => Object::String(b"Old".to_vec(), StringFormat::Literal),
            "DA" => Object::String(b"/Helv 12 Tf 0 g".to_vec(), StringFormat::Literal),
            "Q" => 1,
            "Rect" => vec![10.into(), 20.into(), 210.into(), 60.into()],
            "F" => 4
        });
        let checkbox_id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Widget",
            "FT" => "Btn",
            "T" => Object::String(b"agree".to_vec(), StringFormat::Literal),
            "V" => "Off",
            "Rect" => vec![10.into(), 70.into(), 40.into(), 100.into()],
            "F" => 4
        });
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 200.into()],
            "Contents" => Object::Reference(content_id),
            "Annots" => vec![
                Object::Reference(field_id),
                Object::Reference(checkbox_id)
            ]
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1
            }),
        );
        let helvetica_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding"
        });
        let mut font_dict = Dictionary::new();
        font_dict.set("Helv", Object::Reference(helvetica_id));
        let mut dr = Dictionary::new();
        dr.set("Font", Object::Dictionary(font_dict));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
            "AcroForm" => dictionary! {
                "Fields" => vec![
                    Object::Reference(field_id),
                    Object::Reference(checkbox_id)
                ],
                "NeedAppearances" => true,
                "DR" => Object::Dictionary(dr)
            }
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).expect("save");
        bytes
    }

    let bytes = acroform_pdf();
    let filled = ofdbox_folio_pdf::fill_acroform(&bytes, &[("name", "Bob"), ("agree", "Yes")])
        .expect("fill");
    let document = Document::load_mem(&filled).expect("load filled");
    let catalog = document.catalog().expect("catalog");
    let form = catalog
        .get(b"AcroForm")
        .expect("AcroForm")
        .as_dict()
        .expect("form dict");
    assert_eq!(
        form.get(b"NeedAppearances").expect("flag"),
        &Object::Boolean(false)
    );
    let fields = form
        .get(b"Fields")
        .expect("fields")
        .as_array()
        .expect("array");
    let name_id = match &fields[0] {
        Object::Reference(id) => *id,
        _ => panic!("name field reference"),
    };
    let checkbox_id = match &fields[1] {
        Object::Reference(id) => *id,
        _ => panic!("checkbox reference"),
    };
    let name = document.get_dictionary(name_id).expect("name field");
    assert_eq!(
        name.get(b"V").expect("value"),
        &Object::String(b"Bob".to_vec(), StringFormat::Literal)
    );
    let appearance = name
        .get(b"AP")
        .expect("AP")
        .as_dict()
        .expect("AP dict")
        .get(b"N")
        .expect("normal appearance");
    let appearance_id = match appearance {
        Object::Reference(id) => *id,
        _ => panic!("appearance reference"),
    };
    let stream = document
        .get_object(appearance_id)
        .expect("appearance stream")
        .as_stream()
        .expect("stream");
    let content = String::from_utf8(stream.content.clone()).expect("content utf8");
    assert!(content.contains("(Bob)"), "appearance content: {content}");
    assert!(
        content.contains("/Helv 12 Tf"),
        "appearance content: {content}"
    );
    let checkbox = document.get_dictionary(checkbox_id).expect("checkbox");
    assert_eq!(
        checkbox.get(b"AS").expect("state"),
        &Object::Name(b"Yes".to_vec())
    );
    let states = checkbox
        .get(b"AP")
        .expect("AP")
        .as_dict()
        .expect("AP dict")
        .get(b"N")
        .expect("states")
        .as_dict()
        .expect("state dict");
    assert!(states.get(b"Off").is_ok());
    assert!(states.get(b"Yes").is_ok());
    assert!(ofdbox_folio_pdf::fill_acroform(&bytes, &[("missing", "x")]).is_err());
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn fills_acroform_radio_button_groups_and_existing_states() {
    use lopdf::{Document, Object, Stream, dictionary};

    let mut document = Document::with_version("1.7");
    let off_stream = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let on_a_stream = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let on_b_stream = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let states_b = document.add_object(dictionary! {
        "Off" => Object::Reference(off_stream),
        "B" => Object::Reference(on_b_stream)
    });
    let field_id = document.new_object_id();
    let widget_a = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Parent" => Object::Reference(field_id),
        "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
        "AP" => dictionary! {
            "N" => dictionary! {
                "Off" => Object::Reference(off_stream),
                "A" => Object::Reference(on_a_stream)
            }
        },
        "AS" => "A",
        "F" => 4
    });
    let widget_b = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Parent" => Object::Reference(field_id),
        "Rect" => vec![40.into(), 10.into(), 60.into(), 30.into()],
        "AP" => dictionary! { "N" => Object::Reference(states_b) },
        "AS" => "Off",
        "F" => 4
    });
    document.objects.insert(
        field_id,
        Object::Dictionary(dictionary! {
            "FT" => "Btn",
            "T" => Object::String(b"choice".to_vec(), lopdf::StringFormat::Literal),
            "Ff" => 32768,
            "V" => "A",
            "Kids" => vec![
                Object::Reference(widget_a),
                Object::Reference(widget_b)
            ]
        }),
    );
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()]
    });
    let pages_id = document.new_object_id();
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => Object::Reference(pages_id),
        "AcroForm" => dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
            "NeedAppearances" => true
        }
    });
    document.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");

    let fill = |value: &str| {
        let filled = ofdbox_folio_pdf::fill_acroform(&bytes, &[("choice", value)]).expect("fill");
        let loaded = Document::load_mem(&filled).expect("load");
        let field = loaded.get_dictionary(field_id).expect("field").clone();
        let widget_a = loaded.get_dictionary(widget_a).expect("widget a").clone();
        let widget_b = loaded.get_dictionary(widget_b).expect("widget b").clone();
        (
            field.get(b"V").expect("field value").clone(),
            widget_a.get(b"AS").expect("widget a state").clone(),
            widget_b.get(b"AS").expect("widget b state").clone(),
        )
    };
    assert_eq!(
        fill("B"),
        (
            Object::Name(b"B".to_vec()),
            Object::Name(b"Off".to_vec()),
            Object::Name(b"B".to_vec())
        )
    );
    assert_eq!(
        fill("A"),
        (
            Object::Name(b"A".to_vec()),
            Object::Name(b"A".to_vec()),
            Object::Name(b"Off".to_vec())
        )
    );
    assert_eq!(
        fill("Off"),
        (
            Object::Name(b"Off".to_vec()),
            Object::Name(b"Off".to_vec()),
            Object::Name(b"Off".to_vec())
        )
    );
    assert!(matches!(
        ofdbox_folio_pdf::fill_acroform(&bytes, &[("choice", "Missing")]),
        Err(ofdbox_folio_pdf::PdfError::Unsupported(_))
    ));
}

#[test]
fn writes_output_intents() {
    let mut profile = vec![0_u8; 16];
    profile.extend_from_slice(b"CMYK");
    profile.extend_from_slice(&[0_u8; 16]);
    let mut document = fixed(scene());
    document.output_intents.push(OutputIntentInfo {
        subtype: Some("GTS_PDFA1".to_owned()),
        output_condition_identifier: Some("FOGRA39".to_owned()),
        output_condition: Some("Coated FOGRA39".to_owned()),
        registry_name: Some("http://www.color.org".to_owned()),
        info: Some("Test profile".to_owned()),
        profile: Some(profile.clone()),
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/OutputIntents ["), "{text}");
    assert!(text.contains("/S /GTS_PDFA1"), "{text}");
    assert!(
        text.contains("/OutputConditionIdentifier (FOGRA39)"),
        "{text}"
    );
    assert!(text.contains("/N 4"), "{text}");
    assert!(text.contains("/DestOutputProfile"), "{text}");
    let reader = open_reader(pdf, None).expect("open");
    let intents = &reader.info().output_intents;
    assert_eq!(intents.len(), 1, "output intents: {intents:?}");
    assert_eq!(intents[0].subtype.as_deref(), Some("GTS_PDFA1"));
    assert_eq!(
        intents[0].output_condition_identifier.as_deref(),
        Some("FOGRA39")
    );
    assert_eq!(intents[0].profile.as_deref(), Some(profile.as_slice()));
}

#[test]
fn writes_acroform_fields_from_metadata() {
    let mut document = fixed(scene());
    document.acroform.need_appearances = true;
    document.form_fields.push(FormFieldInfo {
        name: "name".to_owned(),
        kind: Some("Tx".to_owned()),
        value: Some("Alice".to_owned()),
        flags: 4096,
        tooltip: Some("Your name".to_owned()),
        mapping_name: Some("display_name".to_owned()),
        default_value: Some("Bob".to_owned()),
        default_appearance: Some("/Helv 12 Tf 0 g".to_owned()),
        quadding: Some(1),
        max_length: Some(20),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 10.0, 50.0, 12.0),
            rotation: 0,
            background_color: Some(Rgba::from_rgb(255, 255, 0)),
            border_color: Some(Rgba::from_rgb(0, 0, 0)),
            caption: Some("Name".to_owned()),
            flags: Some(4),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/AcroForm "), "{text}");
    assert!(text.contains("/Fields ["), "{text}");
    assert!(!text.contains("/NeedAppearances true"), "{text}");
    assert!(text.contains("/AP << /N "), "{text}");
    assert!(text.contains("/Resources << /Font << /Helv "), "{text}");
    assert!(text.contains("BT /Helv "), "{text}");
    assert!(text.contains("/FT /Tx"), "{text}");
    assert!(text.contains("/T (name)"), "{text}");
    assert!(text.contains("/V (Alice)"), "{text}");
    assert!(text.contains("/DV (Bob)"), "{text}");
    assert!(text.contains("/TU (Your name)"), "{text}");
    assert!(text.contains("/TM (display_name)"), "{text}");
    assert!(text.contains("/DA (/Helv 12 Tf 0 g)"), "{text}");
    assert!(text.contains("/Q 1"), "{text}");
    assert!(text.contains("/MaxLen 20"), "{text}");
    assert!(text.contains("/Kids ["), "{text}");
    assert!(text.contains("/Subtype /Widget"), "{text}");
    assert!(text.contains("/Parent "), "{text}");
    assert!(text.contains("/MK <<"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let reader = open_reader(pdf, None).expect("open");
        let fields = &reader.info().form_fields;
        assert_eq!(fields.len(), 1, "fields: {fields:?}");
        assert_eq!(fields[0].name, "name");
        assert_eq!(fields[0].kind.as_deref(), Some("Tx"));
        assert_eq!(fields[0].value.as_deref(), Some("Alice"));
        assert_eq!(fields[0].widgets.len(), 1);
        assert_eq!(fields[0].widgets[0].page, Some(0));
    }
}

#[test]
fn writes_acroform_appearances_for_choice_and_button_fields() {
    let mut document = fixed(scene());
    document.form_fields.push(FormFieldInfo {
        name: "choice".to_owned(),
        kind: Some("Ch".to_owned()),
        value: Some("2".to_owned()),
        options: vec!["One".to_owned(), "Two".to_owned()],
        option_exports: vec!["1".to_owned(), "2".to_owned()],
        selected_indices: vec![1],
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 10.0, 50.0, 8.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "agree".to_owned(),
        kind: Some("Btn".to_owned()),
        value: Some("Yes".to_owned()),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(70.0, 10.0, 8.0, 8.0),
            appearance_state: Some("Yes".to_owned()),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "group".to_owned(),
        kind: Some("Btn".to_owned()),
        flags: 1 << 15,
        value: Some("B".to_owned()),
        option_exports: vec!["A".to_owned(), "B".to_owned()],
        widgets: vec![
            FormFieldWidgetInfo {
                page: Some(0),
                rect: Rect::new(10.0, 30.0, 8.0, 8.0),
                appearance_state: Some("Off".to_owned()),
                ..FormFieldWidgetInfo::default()
            },
            FormFieldWidgetInfo {
                page: Some(0),
                rect: Rect::new(30.0, 30.0, 8.0, 8.0),
                appearance_state: Some("B".to_owned()),
                ..FormFieldWidgetInfo::default()
            },
        ],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "submit".to_owned(),
        kind: Some("Btn".to_owned()),
        flags: 1 << 16,
        value: Some("Submit".to_owned()),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(60.0, 30.0, 30.0, 10.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(!text.contains("/NeedAppearances true"), "{text}");
    assert!(text.contains("/AP << /N << /Off "), "{text}");
    assert!(text.contains("/AP << /N "), "{text}");
    assert!(text.contains("/Resources << /Font << /Helv "), "{text}");
    assert!(text.contains("(Two)"), "{text}");
    assert!(text.contains("(Submit)"), "{text}");
    assert!(text.contains("/AS /Yes"), "{text}");
    assert!(text.contains("/AS /B"), "{text}");
    assert!(text.contains("/AS /Off"), "{text}");
    assert!(text.contains("/DA (/Helv 12 Tf 0 g)"), "{text}");
}

#[test]
fn writes_list_box_multi_select_and_comb_form_appearances() {
    let mut document = fixed(scene());
    document.form_fields.push(FormFieldInfo {
        name: "tags".to_owned(),
        kind: Some("Ch".to_owned()),
        flags: 1 << 21,
        value: Some("a,c".to_owned()),
        options: vec!["Alpha".to_owned(), "Beta".to_owned(), "Gamma".to_owned()],
        option_exports: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        selected_indices: vec![0, 2],
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 10.0, 80.0, 30.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "code".to_owned(),
        kind: Some("Tx".to_owned()),
        flags: 1 << 24,
        value: Some("AB".to_owned()),
        max_length: Some(4),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 50.0, 80.0, 12.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(!text.contains("/NeedAppearances true"), "{text}");
    assert!(text.contains("(Alpha)"), "{text}");
    assert!(text.contains("(Beta)"), "{text}");
    assert!(text.contains("(Gamma)"), "{text}");
    assert!(text.contains("(A)"), "{text}");
    assert!(text.contains("(B)"), "{text}");
    assert_eq!(
        text.matches("0.72 0.82 1 rg").count(),
        2,
        "both selected list-box rows should be highlighted: {text}"
    );
}

#[test]
fn writes_multiline_password_and_winansi_form_appearances() {
    let mut document = fixed(scene());
    document.form_fields.push(FormFieldInfo {
        name: "notes".to_owned(),
        kind: Some("Tx".to_owned()),
        value: Some("Line one\nLine two".to_owned()),
        flags: 1 << 12,
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 10.0, 80.0, 20.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "secret".to_owned(),
        kind: Some("Tx".to_owned()),
        value: Some("swordfish".to_owned()),
        flags: 1 << 13,
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 40.0, 80.0, 12.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    document.form_fields.push(FormFieldInfo {
        name: "latin".to_owned(),
        kind: Some("Tx".to_owned()),
        value: Some("José".to_owned()),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 70.0, 80.0, 12.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(!text.contains("/NeedAppearances true"), "{text}");
    assert!(text.contains("(Line one)"), "{text}");
    assert!(text.contains("(Line two)"), "{text}");
    assert!(text.contains("(*********)"), "{text}");
    assert!(text.contains("Jos\\351"), "{text}");
}

#[test]
fn keeps_need_appearances_when_text_cannot_be_encoded() {
    let mut document = fixed(scene());
    document.form_fields.push(FormFieldInfo {
        name: "name".to_owned(),
        kind: Some("Tx".to_owned()),
        value: Some("你好".to_owned()),
        widgets: vec![FormFieldWidgetInfo {
            page: Some(0),
            rect: Rect::new(10.0, 10.0, 50.0, 12.0),
            ..FormFieldWidgetInfo::default()
        }],
        ..FormFieldInfo::default()
    });
    let pdf = write_fixed(&document, &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/NeedAppearances true"), "{text}");
    assert!(!text.contains("/AP << /N "), "{text}");
}

#[test]
fn opens_permission_only_encrypted_pdf() {
    let bytes = include_bytes!("fixtures/encrypted_owner.pdf").to_vec();
    let document = open_reader(bytes, None).expect("open");
    assert_eq!(document.info().page_count, 1);
}

#[test]
fn writes_native_pattern_fill() {
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        test_pattern(false, 1.0),
        1.0,
        Rgba::from_rgb(0, 255, 0),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/Type /Pattern"));
    assert!(text.contains("/PatternType 1"));
    assert!(text.contains("/BBox [0 0 10 10]"));
    assert!(text.contains("/XStep 20"));
    assert!(text.contains("/YStep 15"));
    assert!(text.contains("/Matrix [1 0 0 1 5 5]"));
    assert!(text.contains("/Pattern <<"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let pixels = target.data().as_chunks::<4>().0;
        let red = pixels
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        let green = pixels
            .iter()
            .filter(|pixel| pixel[1] > 200 && pixel[0] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        assert!(red > 0, "native pattern fill should paint its red cell");
        assert_eq!(green, 0, "approximation children must not be painted");
    }
}

#[test]
fn writes_unclipped_tiling_pattern() {
    let tiling = TilingElement {
        children: vec![path_rect(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))],
        transform: Matrix::translate(5.0, 5.0),
        bbox: Some(Rect::new(0.0, 0.0, 10.0, 10.0)),
        bbox_clip: None,
        cell_width: 20.0,
        cell_height: 15.0,
        tiling_type: 1,
        isolated: false,
        paint_bounds: Some(Rect::new(0.0, 0.0, 100.0, 100.0)),
        scene_size: Size::new(100.0, 100.0),
    };
    let mut scene = scene();
    scene.root.children.push(Element::Group(Group {
        children: vec![Element::Group(Group {
            tiling: Some(Arc::new(tiling)),
            ..Group::default()
        })],
        ..Group::default()
    }));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/PatternType 1"), "{text}");
    assert!(text.contains("/Pattern <<"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let red = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        assert!(red > 0, "unclipped tiling pattern should paint");
    }
}

#[test]
fn writes_native_pattern_fill_alpha() {
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        test_pattern(false, 0.5),
        0.5,
        Rgba::from_rgb(0, 255, 0),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/PatternType 1"));
    assert!(text.contains("/ExtGState <<"));
    assert!(text.contains("/ca 0.25"));
}

#[test]
fn writes_page_relative_native_pattern_fill() {
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        test_pattern(true, 1.0),
        1.0,
        Rgba::from_rgb(0, 255, 0),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/PatternType 1"), "{text}");
    assert!(text.contains("/Matrix [1 0 0 1 -15 -25]"), "{text}");

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, width, height) = render_pdf(pdf);
        let at = |x: f64, y: f64| {
            let px = (x / 100.0 * width as f64) as usize;
            let py = (y / 100.0 * height as f64) as usize;
            let index = (py * width + px) * 4;
            [
                pixels[index],
                pixels[index + 1],
                pixels[index + 2],
                pixels[index + 3],
            ]
        };
        let painted = at(10.0, 10.0);
        assert!(
            painted[0] > 200 && painted[1] < 80 && painted[2] < 80,
            "page-anchored pattern tile: {painted:?}"
        );
        let gap = at(10.0, 17.5);
        assert!(
            gap[0] > 240 && gap[1] > 240 && gap[2] > 240,
            "gap between page-anchored pattern tiles: {gap:?}"
        );
        let green = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[1] > 200 && pixel[0] < 80 && pixel[2] < 80)
            .count();
        assert_eq!(green, 0, "approximation children must not be painted");
    }
}

#[test]
fn page_relative_pattern_without_origin_uses_native_pattern() {
    let mut pattern = test_pattern(true, 1.0);
    pattern.origin_offset = None;
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        pattern,
        1.0,
        Rgba::from_rgb(0, 255, 0),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/PatternType 1"));
    assert!(text.contains("/Pattern <<"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        let pixels = target.data().as_chunks::<4>().0;
        let red = pixels
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        let green = pixels
            .iter()
            .filter(|pixel| pixel[1] > 200 && pixel[0] < 80 && pixel[2] < 80 && pixel[3] > 0)
            .count();
        assert!(red > 0, "native pattern should paint");
        assert_eq!(green, 0, "approximation children must not be painted");
    }
}

fn test_pattern(relative_to_page: bool, alpha: f32) -> PatternFill {
    PatternFill {
        children: vec![path_rect(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))],
        width: 10.0,
        height: 10.0,
        x_step: Some(20.0),
        y_step: Some(15.0),
        reflect: PatternReflect::Normal,
        relative_to_page,
        origin_offset: relative_to_page.then_some(Point::new(-20.0, -30.0)),
        transform: Some(Matrix::translate(5.0, 5.0)),
        alpha,
    }
}

fn native_pattern_group(pattern: PatternFill, opacity: f32, approximation: Rgba) -> Element {
    let mut clip = Path::new();
    clip.move_to(Point::new(0.0, 0.0));
    clip.line_to(Point::new(100.0, 0.0));
    clip.line_to(Point::new(100.0, 100.0));
    clip.line_to(Point::new(0.0, 100.0));
    clip.close();
    Element::Group(Group {
        clip: Some(Arc::new(Clip {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
        })),
        opacity,
        native_fill: Some(Arc::new(NativeFill::Pattern(pattern))),
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, approximation)],
        ..Group::default()
    })
}

#[test]
fn writes_reflective_pattern_fill() {
    let pattern = PatternFill {
        children: vec![
            path_rect(0.0, 0.0, 10.0, 5.0, Rgba::from_rgb(255, 0, 0)),
            path_rect(0.0, 5.0, 10.0, 5.0, Rgba::from_rgb(0, 0, 255)),
        ],
        width: 10.0,
        height: 10.0,
        x_step: Some(20.0),
        y_step: Some(15.0),
        reflect: PatternReflect::Row,
        relative_to_page: false,
        origin_offset: None,
        transform: Some(Matrix::translate(5.0, 5.0)),
        alpha: 1.0,
    };
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        pattern,
        1.0,
        Rgba::from_rgb(255, 0, 255),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/PatternType 1"));
    assert!(text.contains("/BBox [0 0 10 25]"));
    assert!(text.contains("/XStep 20"));
    assert!(text.contains("/YStep 30"));
    assert!(text.contains("/Matrix [1 0 0 1 5 5]"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, width, height) = render_pdf(pdf);
        let at = |x: f64, y: f64| {
            let px = (x / 100.0 * width as f64) as usize;
            let py = (y / 100.0 * height as f64) as usize;
            let index = (py * width + px) * 4;
            [
                pixels[index],
                pixels[index + 1],
                pixels[index + 2],
                pixels[index + 3],
            ]
        };
        let normal_red = at(10.0, 7.5);
        let normal_blue = at(10.0, 12.5);
        let gap = at(10.0, 17.5);
        let mirrored_blue = at(10.0, 22.5);
        let mirrored_red = at(10.0, 27.5);
        assert!(
            normal_red[0] > 200 && normal_red[1] < 80 && normal_red[2] < 80,
            "normal row top half: {normal_red:?}"
        );
        assert!(
            normal_blue[2] > 200 && normal_blue[0] < 80 && normal_blue[1] < 80,
            "normal row bottom half: {normal_blue:?}"
        );
        assert!(
            gap[0] > 240 && gap[1] > 240 && gap[2] > 240,
            "gap between reflected rows: {gap:?}"
        );
        assert!(
            mirrored_blue[2] > 200 && mirrored_blue[0] < 80 && mirrored_blue[1] < 80,
            "mirrored row top half: {mirrored_blue:?}"
        );
        assert!(
            mirrored_red[0] > 200 && mirrored_red[1] < 80 && mirrored_red[2] < 80,
            "mirrored row bottom half: {mirrored_red:?}"
        );
    }
}

#[test]
fn writes_row_and_column_reflective_pattern() {
    let mut pattern = test_pattern(false, 1.0);
    pattern.reflect = PatternReflect::RowAndColumn;
    let mut scene = scene();
    scene.root.children.push(native_pattern_group(
        pattern,
        1.0,
        Rgba::from_rgb(255, 0, 255),
    ));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/BBox [0 0 30 25]"));
    assert!(text.contains("/XStep 40"));
    assert!(text.contains("/YStep 30"));
}

#[test]
fn writes_native_mesh_fill() {
    let mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::from_rgb(255, 0, 0)),
            mesh_point(100.0, 0.0, Rgba::from_rgb(0, 255, 0)),
            mesh_point(0.0, 100.0, Rgba::from_rgb(0, 0, 255)),
        ],
        None,
        None,
        false,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));
    assert!(text.contains("/BitsPerFlag 8"));
    assert!(text.contains("/Shading <<"));
    assert!(!text.contains("/PatternType 1"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(chunks.iter().any(|pixel| pixel[3] > 0));
        assert_eq!(
            chunks
                .iter()
                .filter(|pixel| pixel[0] > 200 && pixel[2] > 200 && pixel[1] < 80 && pixel[3] > 0)
                .count(),
            0,
            "approximation children must not be painted"
        );
    }
}

#[test]
fn writes_lattice_mesh_fill() {
    let mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::from_rgb(255, 0, 0)),
            mesh_point(100.0, 0.0, Rgba::from_rgb(0, 255, 0)),
            mesh_point(0.0, 100.0, Rgba::from_rgb(0, 0, 255)),
            mesh_point(100.0, 100.0, Rgba::from_rgb(255, 255, 0)),
        ],
        Some(2),
        None,
        false,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, width, height) = render_pdf(pdf);
        let index = ((height / 2) * width + width / 2) * 4;
        let pixel = &pixels[index..index + 4];
        assert!(
            pixel[0] > 200 && (80..=180).contains(&pixel[1]) && pixel[2] < 80 && pixel[3] > 0,
            "lattice mesh center should be orange, got {pixel:?}"
        );
    }
}

#[test]
fn writes_native_mesh_fill_background() {
    let mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::from_rgb(255, 0, 0)),
            mesh_point(100.0, 0.0, Rgba::from_rgb(0, 255, 0)),
            mesh_point(0.0, 100.0, Rgba::from_rgb(0, 0, 255)),
        ],
        None,
        Some(Rgba::from_rgb(255, 0, 255)),
        true,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 255, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, _, _) = render_pdf(pdf);
        let chunks = pixels.as_chunks::<4>().0;
        assert!(
            chunks
                .iter()
                .any(|pixel| pixel[0] > 200 && pixel[2] > 200 && pixel[1] < 80),
            "mesh background should paint"
        );
        assert_eq!(
            chunks
                .iter()
                .filter(|pixel| pixel[0] > 240 && pixel[1] > 240 && pixel[2] > 240 && pixel[3] > 0)
                .count(),
            0,
            "approximation children must not be painted"
        );
    }
}

#[test]
fn writes_native_mesh_fill_alpha() {
    let mut mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::new(255, 0, 0, 128)),
            mesh_point(100.0, 0.0, Rgba::new(0, 255, 0, 128)),
            mesh_point(0.0, 100.0, Rgba::new(0, 0, 255, 128)),
        ],
        None,
        None,
        false,
    );
    mesh.alpha = 0.5;
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, width, height) = render_pdf(pdf);
        let index = ((height / 3) * width + width / 3) * 4;
        let pixel = &pixels[index..index + 4];
        assert!(
            pixel[0] > 180
                && pixel[0] < 240
                && pixel[1] > 180
                && pixel[1] < 240
                && pixel[2] > 180
                && pixel[2] < 240,
            "mesh alpha should blend toward the white page background, got {pixel:?}"
        );
    }
}

#[test]
fn writes_varying_mesh_alpha_with_soft_mask() {
    let mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::new(255, 0, 0, 255)),
            mesh_point(100.0, 0.0, Rgba::new(255, 0, 0, 0)),
            mesh_point(0.0, 100.0, Rgba::new(255, 0, 0, 0)),
        ],
        None,
        None,
        false,
    );
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));
    assert!(text.contains("/SMask"));
    assert!(text.contains("/DeviceGray"));
    assert!(text.contains("/Shading <<"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let (pixels, width, height) = render_pdf(pdf);
        let pixel = |x: usize, y: usize| {
            let index = (y * width + x) * 4;
            [pixels[index], pixels[index + 1], pixels[index + 2]]
        };
        let near_opaque = pixel(width / 10, height / 10);
        let near_transparent = pixel(width / 6, height * 2 / 3);
        for sample in [near_opaque, near_transparent] {
            assert!(
                sample[0] > 200 && sample[1].abs_diff(sample[2]) <= 8,
                "varying-alpha mesh should paint the red mesh, got {sample:?}"
            );
            assert!(
                sample[1] > 10 && sample[1] < 250,
                "varying-alpha mesh should use the soft mask for partial alpha, got {sample:?}"
            );
        }
        assert!(
            near_opaque[1] + 20 < near_transparent[1],
            "opaque mesh corner should be redder than the transparent corner: {near_opaque:?} vs {near_transparent:?}"
        );
    }
}

#[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
fn find_mesh_fill(element: &Element) -> Option<&MeshFill> {
    match element {
        Element::Group(group) => {
            if let Some(NativeFill::Mesh(mesh)) = group.native_fill.as_deref() {
                return Some(mesh);
            }
            group.children.iter().find_map(find_mesh_fill)
        }
        Element::OptionalContent(optional) => optional.children.iter().find_map(find_mesh_fill),
        _ => None,
    }
}

#[test]
fn writes_explicit_triangle_mesh_fill() {
    let mut mesh = test_mesh(
        vec![
            mesh_point(0.0, 0.0, Rgba::from_rgb(255, 0, 0)),
            mesh_point(100.0, 0.0, Rgba::from_rgb(0, 255, 0)),
            mesh_point(100.0, 100.0, Rgba::from_rgb(0, 0, 255)),
            mesh_point(0.0, 100.0, Rgba::from_rgb(255, 255, 0)),
        ],
        None,
        None,
        false,
    );
    mesh.triangles = Some(vec![[1, 2, 3], [1, 3, 0]]);
    let mut scene = scene();
    scene
        .root
        .children
        .push(native_mesh_group(mesh, 1.0, Rgba::from_rgb(255, 0, 255)));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("/ShadingType 4"));

    #[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
    {
        let mut reader = open_reader(pdf, None).expect("open");
        let page = reader.load_page(0).expect("page");
        let mesh = page
            .content
            .root
            .children
            .iter()
            .find_map(find_mesh_fill)
            .expect("explicit triangle mesh readback");
        assert_eq!(mesh.triangles.as_ref().map(Vec::len), Some(2));
        let colors = mesh
            .points
            .iter()
            .map(|point| point.color.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            colors,
            vec![
                Rgba::from_rgb(0, 255, 0),
                Rgba::from_rgb(0, 0, 255),
                Rgba::from_rgb(255, 255, 0),
                Rgba::from_rgb(0, 255, 0),
                Rgba::from_rgb(255, 255, 0),
                Rgba::from_rgb(255, 0, 0),
            ]
        );
    }
}

fn mesh_point(x: f64, y: f64, color: Rgba) -> MeshPoint {
    MeshPoint {
        position: Point::new(x, y),
        color,
    }
}

fn test_mesh(
    points: Vec<MeshPoint>,
    vertices_per_row: Option<usize>,
    back_color: Option<Rgba>,
    extend: bool,
) -> MeshFill {
    MeshFill {
        points,
        triangles: None,
        vertices_per_row,
        back_color,
        extend,
        alpha: 1.0,
    }
}

fn native_mesh_group(mesh: MeshFill, opacity: f32, approximation: Rgba) -> Element {
    let mut clip = Path::new();
    clip.move_to(Point::new(0.0, 0.0));
    clip.line_to(Point::new(100.0, 0.0));
    clip.line_to(Point::new(100.0, 100.0));
    clip.line_to(Point::new(0.0, 100.0));
    clip.close();
    Element::Group(Group {
        clip: Some(Arc::new(Clip {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
        })),
        opacity,
        native_fill: Some(Arc::new(NativeFill::Mesh(mesh))),
        children: vec![path_rect(0.0, 0.0, 100.0, 100.0, approximation)],
        ..Group::default()
    })
}

#[cfg(all(feature = "hayro-syntax", not(feature = "lopdf-pdf")))]
fn render_pdf(pdf: Vec<u8>) -> (Vec<u8>, usize, usize) {
    let mut reader = open_reader(pdf, None).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    (
        target.data().to_vec(),
        usize::from(target.width()),
        usize::from(target.height()),
    )
}

#[test]
fn tiny_path_transforms_keep_their_scale() {
    let mut path = Path::new();
    path.move_to(Point::new(0.0, 0.0));
    path.line_to(Point::new(1_000_000.0, 0.0));
    path.line_to(Point::new(1_000_000.0, 500_000.0));
    path.line_to(Point::new(0.0, 500_000.0));
    path.close();
    let mut group = Group::new(Matrix::new(0.000012, 0.0, 0.0, 0.000012, 10.0, 20.0));
    group.children.push(Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(Rgba::from_rgb(0, 128, 0))),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let mut scene = scene();
    scene.root.children.push(Element::Group(group));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(text.contains("0.000012"), "tiny scale was rounded away");
    assert!(text.contains("0 0.502 0 rg"));
}

#[test]
fn small_matrix_scales_keep_relative_precision() {
    let mut group = Group::new(Matrix::new(0.0069402795, 0.0, 0.0, 0.0069402795, 8.0, 6.0));
    group.children.push(Element::Path(PathElement {
        path: Arc::new({
            let mut path = Path::new();
            path.move_to(Point::new(0.0, 0.0));
            path.line_to(Point::new(18000.0, 0.0));
            path
        }),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
        stroke: None,
        rule: FillRule::NonZero,
    }));
    let mut scene = scene();
    scene.root.children.push(Element::Group(group));
    let pdf = write_fixed(&fixed(scene), &PdfOptions::default()).expect("pdf");
    let text = pdf_text(&pdf);
    assert!(
        text.contains("0.0069403"),
        "small transform scale lost precision"
    );
}
