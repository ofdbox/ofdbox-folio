//! Reading tests for OFD annotation metadata.

use std::io::{Cursor, Write};

use ofdbox_folio_ir::{
    AnnotationAction, AnnotationActionValue, DocumentSource, Element, LinkTarget, Matrix,
};
use ofdbox_folio_ofd::{OfdDocument, OfdReadOptions};

fn ofd_with_annotation(annotation_page_id: &str) -> Vec<u8> {
    let annotation_index = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Annotations xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Page PageID="{annotation_page_id}"><ofd:FileLoc>Page_0/Annotation.xml</ofd:FileLoc></ofd:Page>
</ofd:Annotations>"#
    );
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let entries = [
        (
            "OFD.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>annotations</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
        ),
        (
            "Doc_0/Document.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>50</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
  <ofd:Annotations>Annots/Annotations.xml</ofd:Annotations>
</ofd:Document>"#,
        ),
        (
            "Doc_0/Pages/Page_0/Content.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:Area>
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#,
        ),
        ("Doc_0/Annots/Annotations.xml", annotation_index.as_str()),
        (
            "Doc_0/Annots/Page_0/Annotation.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:PageAnnot xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Annot Type="Stamp" ID="42" Creator="Test" LastModDate="2023-06-24 16:32:03" Visible="false" Print="false" NoZoom="true" NoRotate="true" ReadOnly="true" Subtype="SignatureInFile">
    <ofd:Remark>hello</ofd:Remark>
    <ofd:Parameters><ofd:Parameter Name="Author">root</ofd:Parameter></ofd:Parameters>
    <ofd:Appearance Boundary="10 20 30 40">
      <ofd:PathObject ID="43" Boundary="0 0 30 40" Fill="true" Stroke="false">
        <ofd:AbbreviatedData>M 0 0 L 30 0 L 30 40 L 0 40 C</ofd:AbbreviatedData>
        <ofd:Actions>
          <ofd:Action Event="Click"><ofd:URI URI="https://example.test"/></ofd:Action>
          <ofd:Action Event="DO"><ofd:Goto><ofd:Dest Type="Fit" PageID="1"/></ofd:Goto></ofd:Action>
        </ofd:Actions>
      </ofd:PathObject>
    </ofd:Appearance>
  </ofd:Annot>
  <ofd:Annot Type="Path" ID="44" Creator="" LastModDate="" Visible="true" Print="true" Subtype="None">
    <ofd:Appearance>
      <ofd:PathObject ID="45" Boundary="50 60 10 5" Fill="true" Stroke="false">
        <ofd:AbbreviatedData>M 0 0 L 10 0 L 10 5 L 0 5 C</ofd:AbbreviatedData>
      </ofd:PathObject>
      <ofd:PathObject ID="46" Boundary="65 60 5 5" Fill="true" Stroke="false">
        <ofd:AbbreviatedData>M 0 0 L 5 0 L 5 5 L 0 5 C</ofd:AbbreviatedData>
      </ofd:PathObject>
    </ofd:Appearance>
  </ofd:Annot>
</ofd:PageAnnot>"#,
        ),
    ];
    for (name, content) in entries {
        zip.start_file(name, options).expect("zip entry");
        zip.write_all(content.as_bytes()).expect("zip write");
    }
    zip.finish().expect("zip finish").into_inner()
}

fn ofd_with_page_and_object_actions() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let entries = [
        (
            "OFD.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>actions</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
        ),
        (
            "Doc_0/Document.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>50</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#,
        ),
        (
            "Doc_0/Pages/Page_0/Content.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:Area>
  <ofd:Actions>
    <ofd:Action Event="Click"><ofd:URI URI="https://page.test"/></ofd:Action>
  </ofd:Actions>
  <ofd:Content><ofd:Layer ID="2">
    <ofd:PathObject ID="10" Boundary="10 20 30 40" Fill="true" Stroke="false">
      <ofd:AbbreviatedData>M 10 20 L 40 20 L 40 60 L 10 60 C</ofd:AbbreviatedData>
      <ofd:Actions>
        <ofd:Action Event="Click"><ofd:URI URI="https://object.test"/></ofd:Action>
        <ofd:Action Event="DO"><ofd:Goto><ofd:Dest Type="Fit" PageID="1"/></ofd:Goto></ofd:Action>
      </ofd:Actions>
    </ofd:PathObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#,
        ),
    ];
    for (name, content) in entries {
        zip.start_file(name, options).expect("zip entry");
        zip.write_all(content.as_bytes()).expect("zip write");
    }
    zip.finish().expect("zip finish").into_inner()
}

#[test]
fn reads_page_and_object_actions_as_link_areas() {
    let mut document = OfdDocument::open_bytes(
        ofd_with_page_and_object_actions(),
        OfdReadOptions::default(),
    )
    .expect("open");
    let page = document.load_page(0).expect("page");
    assert!(
        page.links
            .iter()
            .any(|link| link.target == LinkTarget::Uri("https://page.test".to_owned()))
    );
    let object = page
        .links
        .iter()
        .find(|link| link.target == LinkTarget::Uri("https://object.test".to_owned()))
        .expect("object URI action");
    assert_eq!(object.rect.x, 10.0);
    assert_eq!(object.rect.y, 20.0);
    assert_eq!(object.rect.width, 30.0);
    assert_eq!(object.rect.height, 40.0);
    assert!(
        page.links
            .iter()
            .any(|link| link.target == LinkTarget::Page(0))
    );
}

#[test]
fn reads_committed_annotation_action_fixture() {
    let bytes = include_bytes!("fixtures/annotation-actions.ofd").to_vec();
    let mut document =
        OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open fixture");
    let info = document.info();
    assert_eq!(info.annotations.len(), 2);
    assert_eq!(
        info.annotations[0].actions,
        vec![
            AnnotationAction {
                event: "A".to_owned(),
                kind: "Uri".to_owned(),
                target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                parameters: Vec::new(),
                next: Vec::new(),
            },
            AnnotationAction {
                event: "DO".to_owned(),
                kind: "Goto".to_owned(),
                target: Some(LinkTarget::Page(0)),
                parameters: Vec::new(),
                next: Vec::new(),
            },
        ]
    );
    assert_eq!(
        info.annotations[0].parameters,
        vec![(
            "Author".to_owned(),
            AnnotationActionValue::Text("root".to_owned())
        )]
    );
    let page = document.load_page(0).expect("load page");
    let annotations = page
        .content
        .root
        .children
        .iter()
        .filter_map(|element| match element {
            Element::Annotation(annotation) => Some(annotation),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(annotations.len(), 2);
    assert_eq!(annotations[0].info.actions.len(), 2);
    assert_eq!(annotations[1].info.actions.len(), 0);
}

#[test]
fn reads_annotation_metadata_into_document_info() {
    let document =
        OfdDocument::open_bytes(ofd_with_annotation("1"), OfdReadOptions::default()).expect("open");
    let info = document.info();
    assert_eq!(info.annotations.len(), 2);
    let annotation = &info.annotations[0];
    assert_eq!(annotation.page, Some(0));
    assert_eq!(annotation.subtype, "Stamp");
    assert_eq!(
        annotation.rect,
        ofdbox_folio_ir::Rect::new(10.0, 20.0, 30.0, 40.0)
    );
    assert_eq!(annotation.contents.as_deref(), Some("hello"));
    assert_eq!(annotation.author.as_deref(), Some("Test"));
    assert_eq!(annotation.name.as_deref(), Some("42"));
    assert_eq!(
        annotation.appearance_state.as_deref(),
        Some("SignatureInFile")
    );
    assert_eq!(annotation.flags, (1 << 1) | (1 << 3) | (1 << 4) | (1 << 6));
    assert_eq!(
        annotation.actions,
        vec![
            AnnotationAction {
                event: "A".to_owned(),
                kind: "Uri".to_owned(),
                target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                parameters: Vec::new(),
                next: Vec::new(),
            },
            AnnotationAction {
                event: "DO".to_owned(),
                kind: "Goto".to_owned(),
                target: Some(LinkTarget::Page(0)),
                parameters: Vec::new(),
                next: Vec::new(),
            },
        ]
    );
    assert!(annotation.has_appearance);
    let modified = annotation.modified_at.expect("modified date");
    assert_eq!((modified.year, modified.month, modified.day), (2023, 6, 24));
    assert_eq!(
        (modified.hour, modified.minute, modified.second),
        (16, 32, 3)
    );

    let annotation = &info.annotations[1];
    assert_eq!(annotation.page, Some(0));
    assert_eq!(annotation.subtype, "Path");
    assert_eq!(
        annotation.rect,
        ofdbox_folio_ir::Rect::new(50.0, 60.0, 20.0, 5.0)
    );
    assert_eq!(annotation.author, None);
    assert_eq!(annotation.name.as_deref(), Some("44"));
    assert_eq!(annotation.appearance_state.as_deref(), Some("None"));
    assert_eq!(annotation.flags, (1 << 2) | (1 << 6));
    assert!(annotation.has_appearance);
    assert!(annotation.modified_at.is_none());
    assert_eq!(annotation.additional_actions, Vec::<String>::new());
}

#[test]
fn reads_annotation_elements_with_appearance() {
    let mut document =
        OfdDocument::open_bytes(ofd_with_annotation("1"), OfdReadOptions::default()).expect("open");
    let page = document.load_page(0).expect("load page");
    let annotations: Vec<_> = page
        .content
        .root
        .children
        .iter()
        .filter_map(|element| match element {
            Element::Annotation(annotation) => Some(annotation),
            _ => None,
        })
        .collect();
    assert_eq!(annotations.len(), 2);
    assert_eq!(annotations[0].info.name.as_deref(), Some("42"));
    assert_eq!(annotations[0].info.actions.len(), 2);
    assert_eq!(
        annotations[0].parameters,
        vec![(
            "Author".to_owned(),
            AnnotationActionValue::Text("root".to_owned())
        )]
    );
    assert_eq!(annotations[0].appearance.children.len(), 1);
    assert_eq!(annotations[0].appearance.transform, Matrix::IDENTITY);
    assert!(!annotations[0].info.is_visible_for_rendering());
    assert_eq!(annotations[1].info.name.as_deref(), Some("44"));
    assert!(annotations[1].parameters.is_empty());
    assert_eq!(annotations[1].appearance.children.len(), 2);
    assert_eq!(
        annotations[1].appearance.transform,
        Matrix::translate(-50.0, -60.0)
    );
    assert!(annotations[1].info.is_visible_for_rendering());
}

#[test]
fn falls_back_to_page_number_when_annotation_page_id_does_not_match() {
    let mut document = OfdDocument::open_bytes(
        ofd_with_annotation("missing-page-id"),
        OfdReadOptions::default(),
    )
    .expect("open");
    let info = document.info();
    assert_eq!(info.annotations.len(), 2);
    assert_eq!(info.annotations[0].page, Some(0));
    assert_eq!(info.annotations[1].page, Some(0));
    let page = document.load_page(0).expect("load page");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .filter(|element| matches!(element, Element::Annotation(_)))
            .count(),
        2
    );
}
