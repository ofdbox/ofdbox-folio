//! Reading tests for OFD signature metadata.

use std::io::{Cursor, Write};

use ofdbox_folio_ir::{DocumentSource, FixedDocument, SignatureInfo};
use ofdbox_folio_ofd::{
    OfdDocument, OfdReadOptions, OfdWriteOptions, SignedValueProducer, SigningContext,
    SigningRequest, sign_package_with_report, write_fixed,
};

fn ofd_with_signature() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    let entries = [
        (
            "OFD.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>signatures</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
    <ofd:Signatures>/Doc_0/Signs/Signatures.xml</ofd:Signatures>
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
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#,
        ),
        (
            "Doc_0/Signs/Signatures.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Signatures xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:MaxSignId>42</ofd:MaxSignId>
  <ofd:Signature ID="42" Type="Sign" BaseLoc="Sign_0/Signature.xml"/>
  <ofd:Signature ID="43" Type="Seal" BaseLoc="Sign_1/Signature.xml"/>
</ofd:Signatures>"#,
        ),
        (
            "Doc_0/Signs/Sign_0/Signature.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Signature xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:SignedInfo>
    <ofd:Provider ProviderName="TestProvider" Company="Example" Version="1.2" ProtocolVer="1.0"/>
    <ofd:SignatureMethod>1.2.840.113549.1.1.11</ofd:SignatureMethod>
    <ofd:SignatureDateTime>20260624163203</ofd:SignatureDateTime>
    <ofd:References CheckMethod="SHA1">
      <ofd:Reference FileRef="/OFD.xml"><ofd:CheckValue>AAAA</ofd:CheckValue></ofd:Reference>
    </ofd:References>
    <ofd:StampAnnot ID="1" PageRef="1" Boundary="10 20 30 40" Clip="1 2 3 4"/>
    <ofd:Seal><ofd:BaseLoc>Seal_0/Seal.xml</ofd:BaseLoc></ofd:Seal>
  </ofd:SignedInfo>
  <ofd:SignedValue>/Doc_0/Signs/Sign_0/SignedValue.dat</ofd:SignedValue>
</ofd:Signature>"#,
        ),
        ("Doc_0/Signs/Sign_0/SignedValue.dat", "signature-bytes"),
        ("Doc_0/Signs/Sign_0/Seal_0/Seal.xml", "seal-bytes"),
    ];
    for (name, content) in entries {
        zip.start_file(name, options).expect("zip entry");
        zip.write_all(content.as_bytes()).expect("zip write");
    }
    zip.finish().expect("zip finish").into_inner()
}

fn attribute<'a>(signature: &'a SignatureInfo, name: &str) -> Option<&'a str> {
    signature
        .attributes
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[test]
fn signs_ofd_package_with_producer() {
    struct TestProducer;

    impl SignedValueProducer for TestProducer {
        fn supports(&self, _signature_method: &str) -> bool {
            true
        }

        fn digest(&self, data: &[u8]) -> Result<Vec<u8>, ofdbox_core::OfdError> {
            Ok(data.to_vec())
        }

        fn produce(&self, context: &SigningContext<'_>) -> Result<Vec<u8>, ofdbox_core::OfdError> {
            Ok(context.content.to_vec())
        }
    }

    let request = SigningRequest::new("1.2.156.10197.1.501", "20260624163203");
    let (bytes, report) = sign_package_with_report(ofd_with_signature(), &request, &TestProducer)
        .expect("sign package");
    assert!(!report.signature_id.is_empty());
    assert!(!report.protected.is_empty());
    let written = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("reopen");
    assert_eq!(written.info().signatures.len(), 2);
    assert!(
        written
            .info()
            .signatures
            .iter()
            .any(|signature| signature.name.as_deref() == Some(report.signature_id.as_str()))
    );
}

#[test]
fn reads_committed_signed_fixture() {
    let bytes = include_bytes!("fixtures/signed.ofd").to_vec();
    let document = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open fixture");
    assert_eq!(document.info().signatures.len(), 1);
    let signature = &document.info().signatures[0];
    assert_eq!(signature.name.as_deref(), Some("42"));
    assert_eq!(signature.contents, b"signature-bytes");
    assert_eq!(attribute(signature, "ofd.provider"), Some("TestProvider"));
}

#[test]
fn reads_signature_metadata_into_document_info() {
    let document =
        OfdDocument::open_bytes(ofd_with_signature(), OfdReadOptions::default()).expect("open");
    let info = document.info();
    assert_eq!(info.signatures.len(), 1);
    let signature = &info.signatures[0];
    assert_eq!(signature.name.as_deref(), Some("42"));
    assert_eq!(signature.signed_at.as_deref(), Some("20260624163203"));
    let date = signature.signed_at_datetime.expect("signing date");
    assert_eq!(
        (
            date.year,
            date.month,
            date.day,
            date.hour,
            date.minute,
            date.second
        ),
        (2026, 6, 24, 16, 32, 3)
    );
    assert_eq!(signature.contents, b"signature-bytes");
    assert_eq!(signature.contents_bytes, 15);
    assert_eq!(signature.seal.as_deref(), Some(b"seal-bytes".as_slice()));
    assert_eq!(attribute(signature, "ofd.type"), Some("Sign"));
    assert_eq!(
        attribute(signature, "ofd.base_loc"),
        Some("Sign_0/Signature.xml")
    );
    assert_eq!(
        attribute(signature, "ofd.entry"),
        Some("Doc_0/Signs/Sign_0/Signature.xml")
    );
    assert_eq!(attribute(signature, "ofd.provider"), Some("TestProvider"));
    assert_eq!(
        attribute(signature, "ofd.provider.company"),
        Some("Example")
    );
    assert_eq!(attribute(signature, "ofd.provider.version"), Some("1.2"));
    assert_eq!(
        attribute(signature, "ofd.provider.protocol_version"),
        Some("1.0")
    );
    assert_eq!(
        attribute(signature, "ofd.signature_method"),
        Some("1.2.840.113549.1.1.11")
    );
    assert_eq!(attribute(signature, "ofd.check_method"), Some("SHA1"));
    assert_eq!(
        attribute(signature, "ofd.signed_value"),
        Some("/Doc_0/Signs/Sign_0/SignedValue.dat")
    );
    assert_eq!(
        attribute(signature, "ofd.signed_value_entry"),
        Some("Doc_0/Signs/Sign_0/SignedValue.dat")
    );
    assert_eq!(
        attribute(signature, "ofd.seal_base_loc"),
        Some("Seal_0/Seal.xml")
    );
    assert_eq!(
        attribute(signature, "ofd.reference.0.file_ref"),
        Some("/OFD.xml")
    );
    assert_eq!(
        attribute(signature, "ofd.reference.0.check_value"),
        Some("AAAA")
    );
    assert_eq!(attribute(signature, "ofd.stamp_annot.0.id"), Some("1"));
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.page_ref"),
        Some("1")
    );
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.boundary"),
        Some("10 20 30 40")
    );
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.clip"),
        Some("1 2 3 4")
    );
}

#[test]
fn writes_signature_metadata_and_signed_values() {
    let mut reader =
        OfdDocument::open_bytes(ofd_with_signature(), OfdReadOptions::default()).expect("open");
    let mut document = FixedDocument::default();
    document.pages.push(reader.load_page(0).expect("load page"));
    document.signatures = reader.info().signatures.clone();
    let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
    let written = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("reopen");
    assert_eq!(written.info().signatures.len(), 1);
    let signature = &written.info().signatures[0];
    assert_eq!(signature.name.as_deref(), Some("42"));
    assert_eq!(signature.contents, b"signature-bytes");
    assert_eq!(signature.seal.as_deref(), Some(b"seal-bytes".as_slice()));
    assert_eq!(signature.signed_at.as_deref(), Some("20260624163203"));
    assert_eq!(attribute(signature, "ofd.type"), Some("Sign"));
    assert_eq!(attribute(signature, "ofd.provider"), Some("TestProvider"));
    assert_eq!(
        attribute(signature, "ofd.provider.company"),
        Some("Example")
    );
    assert_eq!(
        attribute(signature, "ofd.signature_method"),
        Some("1.2.840.113549.1.1.11")
    );
    assert_eq!(attribute(signature, "ofd.check_method"), Some("SHA1"));
    assert_eq!(
        attribute(signature, "ofd.signed_value"),
        Some("/Doc_0/Signs/Sign_0/SignedValue.dat")
    );
    assert_eq!(
        attribute(signature, "ofd.reference.0.file_ref"),
        Some("/OFD.xml")
    );
    assert_eq!(
        attribute(signature, "ofd.reference.0.check_value"),
        Some("AAAA")
    );
    assert_eq!(attribute(signature, "ofd.stamp_annot.0.id"), Some("1"));
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.page_ref"),
        Some("1")
    );
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.boundary"),
        Some("10 20 30 40")
    );
    assert_eq!(
        attribute(signature, "ofd.stamp_annot.0.clip"),
        Some("1 2 3 4")
    );
    assert_eq!(attribute(signature, "ofd.seal_base_loc"), Some("Seal.esl"));
}
