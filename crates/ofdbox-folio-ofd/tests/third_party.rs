//! Regression coverage for third-party OFD documents checked into `tests/fixtures`.

use ofdbox_folio_ir::{AnnotationActionValue, DocumentSource, FixedDocument, LinkTarget};
use ofdbox_folio_ofd::{OfdDocument, OfdReadOptions, OfdWriteOptions, write_fixed};

const TEMPLATE: &[u8] = include_bytes!("fixtures/third-party-template.ofd");
const ANNOTATION_ACTIONS: &[u8] = include_bytes!("fixtures/third-party-annotation-actions.ofd");
const SIGNED: &[u8] = include_bytes!("fixtures/third-party-signed.ofd");

fn fixed_from(reader: &mut OfdDocument) -> FixedDocument {
    let info = reader.info().clone();
    let mut document = FixedDocument {
        metadata: info.metadata,
        outline: info.outline,
        ..FixedDocument::default()
    };
    for index in 0..info.page_count {
        document
            .pages
            .push(reader.load_page(index).expect("load page"));
    }
    document.signatures = info.signatures;
    document
}

#[test]
fn reads_third_party_template_layers_and_round_trips_them() {
    let mut reader = OfdDocument::open_bytes(TEMPLATE.to_vec(), OfdReadOptions::default())
        .expect("open third-party template");
    assert_eq!(reader.page_count(), 2);
    let page = reader.load_page(0).expect("load template page");
    assert!(
        !page.templates.is_empty(),
        "fixture should reference at least one template layer"
    );
    let document = fixed_from(&mut reader);
    let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
    let mut written = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("reopen");
    assert_eq!(written.page_count(), 2);
    assert!(
        !written
            .load_page(0)
            .expect("load written template page")
            .templates
            .is_empty()
    );
}

#[test]
fn reads_third_party_annotation_actions() {
    let mut reader =
        OfdDocument::open_bytes(ANNOTATION_ACTIONS.to_vec(), OfdReadOptions::default())
            .expect("open third-party annotations");
    let info = reader.info();
    assert_eq!(info.annotations.len(), 2);
    for annotation in &info.annotations {
        assert_eq!(annotation.actions.len(), 1);
        let action = &annotation.actions[0];
        assert_eq!(action.event, "A");
        assert_eq!(action.kind, "Uri");
        assert!(
            matches!(&action.target, Some(LinkTarget::Uri(uri)) if uri.starts_with("http")),
            "unexpected action target: {:?}",
            action.target
        );
        assert!(annotation.parameters.iter().any(|(key, value)| {
            key == "Author" && *value == AnnotationActionValue::Text("root".to_owned())
        }));
    }
    let page = reader.load_page(0).expect("load page");
    assert!((page.content.size.width - 210.0).abs() < 0.01);
    assert!((page.content.size.height - 297.0).abs() < 0.01);
}

#[test]
fn writes_third_party_signature_metadata() {
    let mut reader =
        OfdDocument::open_bytes(SIGNED.to_vec(), OfdReadOptions::default()).expect("open signed");
    let signatures = reader.info().signatures.clone();
    assert_eq!(signatures.len(), 2);
    assert!(
        signatures
            .iter()
            .all(|signature| !signature.contents.is_empty())
    );
    let document = fixed_from(&mut reader);
    let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write signed");
    let written = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("reopen signed");
    let round_tripped = &written.info().signatures;
    assert_eq!(round_tripped.len(), signatures.len());
    for (original, written) in signatures.iter().zip(round_tripped) {
        assert_eq!(written.name, original.name);
        assert_eq!(written.contents, original.contents);
        assert_eq!(written.attributes.len(), original.attributes.len());
    }
}
