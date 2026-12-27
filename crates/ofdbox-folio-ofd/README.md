English | [简体中文](README.zh-CN.md)

# ofdbox-folio-ofd

OFD read/write adapter for [`ofdbox-folio`](../../README.md): it parses OFD packages into Fixed IR pages and writes Fixed IR back out as an OFD 1.0 package, sharing one package model across both directions.

## Public Entry Points

- `OfdDocument` implements `DocumentSource`: open with `open_path()`, `open_path_with_fonts()`, `open_bytes()` or `open_bytes_with_fonts()`, then use `page_info()`, `load_page()`, `load_attachment()`, `font_names()`, `info()` and `resources()`.
- `write_fixed()` writes a `FixedDocument` with `OfdWriteOptions` (`creator`, optional fixed `doc_id`).
- `probe()` detects an OFD package without parsing pages; `OfdReadOptions` controls annotations, the unsupported-feature policy, image limits, lenient parsing and decryption (`password`, `certificate_private_key`).
- `LenientMode`, `OfdRepair` and `OfdDiagnostic` report the repairs performed while reading; `OfdError` is the adapter error type.

### Example

```rust
use ofdbox_folio::ir::FixedDocument;
use ofdbox_folio::ofd::{OfdWriteOptions, write_fixed};

let bytes = write_fixed(&document, &OfdWriteOptions::default())?;
```

## Coverage

The writer consumes Fixed IR and emits an OFD 1.0 package (`Version="1.0"`). It lives in `ofdbox-folio-ofd` alongside the reader, so both directions share one package model.

### Package Coverage

Paths, text (with `CGTransform` and `DeltaX/DeltaY`), images, group clipping, group opacity through `CompositeObject`/`CompositeGraphicUnit` resources, axial/radial gradients, font names and embedded font bytes. Group blend modes and soft masks are not represented by OFD; group clipping is distributed to children, and group shadows are silhouettes with a 3x3 translucent-layer approximation for blur. By default unsupported blend/mask/isolation/knockout state is approximated; `OfdWriteOptions::unsupported_group_policy = UnsupportedGroupPolicy::Rasterize { dpi }` instead rasterizes pages containing those effects through the CPU renderer and writes one full-page image, skipping pages with annotations so their metadata remains representable.

Page annotations round-trip as `Element::Annotation` entries with metadata, OFD `Parameters` and local appearance; the writer emits `Annots/Annotations.xml` and per-page annotation files. OFD signature index, description metadata, raw `SignedValue` bytes and referenced seal files are exposed through `DocumentInfo.signatures` and `SignatureInfo::attributes`; `FixedDocument.signatures` can import them, and the writer re-emits `Signs/Signatures.xml`, per-signature descriptions, `SignedValue.dat` payloads and `Seal.esl` seal copies. `sign_package`, `sign_package_with_report` and `write_signed_fixed` add new signatures through the `SignedValueProducer` contract (with `Sm2SignedDataProducer` re-exported); stamp appearances are supported through `SigningRequest::stamps`. Rewriting content and references means existing cryptographic signatures are not preserved as valid signatures.

The object `Boundary` covers the whole page, with the actual position carried by the `CTM`; line position deltas come directly from glyph-local coordinates, avoiding the deviation introduced by font metrics.

### Fonts

Embedded fonts are subsetted as TrueType based on the characters actually used in the document (glyph IDs are preserved, only unused outlines are cleared, and composite glyph dependencies are kept along with them); when a font cannot be subsetted, it is embedded in full. By default a fixed ZIP timestamp and a content-digest `DocID` are used, so the same input produces the same bytes.

## Known Limitations

- Native OFD `Pattern` and Gouraud/mesh fills are preserved from the reader and written when the
  Fixed IR group carries that native metadata; other pattern-like approximations remain vector
  fallbacks. Mesh fills with explicit triangle lists (for example preserved from PDF) are written
  from their approximation children because OFD Gouraud points do not preserve those triangles.
- Group opacity is represented by OFD `CompositeObject`/`CompositeGraphicUnit` resources so
  overlapping children composite as a unit, but group blend modes, isolated/knockout semantics and
  soft masks are not represented by OFD; group clipping is distributed to child objects, and
  group shadows are silhouettes without true blur; a 3x3 translucent-layer kernel approximates blur.
- OFD annotations round-trip metadata, parameters and local appearance as `Element::Annotation`;
  `DocumentInfo.annotations` exposes the same metadata including parameters. URI/Goto
  actions on annotation appearance objects are retained as `AnnotationInfo.actions` and
  written back to the first appearance object; page and object URI/Goto actions become
  `Page.links` link areas, while other action kinds/events are skipped; an action-bearing annotation without an
  appearance gets a zero-size carrier path, and other action kinds and forms are not
  preserved. Signature metadata, `SignedValue` payloads and `Seal` files are re-emitted,
  but rewriting an OFD package invalidates its signatures. New signatures can be added
  with `sign_package`/`write_signed_fixed` and a `SignedValueProducer`; existing signature
  validation is not implemented.

## See Also

- [Architecture](../../docs/architecture.md) · [架构](../../docs/architecture.zh-CN.md)
- [ofdbox-folio-ir](../ofdbox-folio-ir) — the Fixed IR, `DocumentSource` and resource contracts used here.
- [ofdbox-folio-pdf](../ofdbox-folio-pdf) — the other fixed-layout adapter, writing from the same Fixed IR.
- [ofdbox-folio-render](../ofdbox-folio-render) — rasterizes the pages this crate reads.
