English | [简体中文](README.zh-CN.md)

# ofdbox-folio-docx

DOCX read/write adapter for [`ofdbox-folio`](../../README.md): it parses DOCX packages into Flow IR with `read_flow()` and writes Flow IR back into a DOCX package with `write_flow()`.

## Public Entry Points

- `read_flow()` and `read_flow_path()` return a `FlowDocument` from DOCX bytes or a file; `DocxReadOptions` bounds the size of a single decompressed part.
- `write_flow()` returns the DOCX bytes, `write_flow_with_report()` also returns the degradation diagnostics, and `write_flow_path()` writes straight to a file; all three take `DocxWriteOptions`.
- `probe()` checks whether the bytes are a DOCX (a ZIP containing `word/document.xml`); `DocxError` is the adapter error type.

This crate does not touch Fixed IR and does no layout or rendering; DOCX layout approximates Word but does not promise line-by-line fidelity.

## Coverage

`ofdbox_folio::docx::write_flow()` writes Flow IR into a DOCX package (`[Content_Types].xml`, `document.xml`, `styles.xml`, `settings.xml`, `numbering.xml` when needed, headers and footers, `footnotes.xml`/`endnotes.xml`, `media/*`, `docProps`), covering sections and page setup (including columns, section start, page-number format/start, vertical alignment, line numbering, title page and even/odd header flags), paragraph and character formatting, native list numbering (levels, start values, indents, restart rules and marker run properties), named styles (including table style definitions, look flags and conditional shading/paragraph formats), tab stops and leaders, tables (including table style IDs), inline and floating images, headers and footers, `PAGE`/`NUMPAGES` fields, hyperlinks, footnote and endnote references, automatic TOC fields, bookmarks and outline levels. ZIP timestamps are fixed, so the same input produces the same bytes; `write_flow_with_report()` additionally returns degradation diagnostics. DOCX reading is dispatched by the unified reader (`read_flow` + layout + `FixedDocumentSource`); see [facade & reader](../ofdbox-folio/README.md).

## Known Limitations

- Styles are resolved field by field through the OOXML cascade (document defaults → paragraph style chain → character style chain → direct formatting) and exported to Flow IR as resolved property values, while paragraphs and runs retain their style IDs. The writer emits the named paragraph/character styles again, including `based_on`, default-style IDs and paragraph-style character properties; original absent-vs-explicit overrides and unmodelled style metadata such as `next`/`link`/hidden flags are not preserved.
- Layout applies the paragraph properties of named paragraph styles; character properties carried by a named paragraph style are preserved for DOCX writeback, while readers already flatten those character properties into each run's direct style.
- Native list numbering round-trips level format, marker template, start value, indent, restart rule and marker run properties (`ListLevel.style`, covering font, size, bold/italic, colour and other Flow text-style fields). Per-instance `w:lvlOverride` entries preserve their start override and replacement level against the base abstract levels. Picture bullets retain a `ListLevel.picture` image asset, and the writer emits `w:numPicBullet` VML definitions plus `numbering.xml.rels` media relationships; the layout stage still renders their marker as a text fallback. Each numId still emits its own abstract definition. Readers still insert the rendered marker into paragraph runs for layout; the writer strips that prefix when it emits native numbering.
- Named table styles round-trip borders, cell padding, alignment, width, table look flags, cell paragraph properties and conditional shading/paragraph formats; conditional border/run properties and other unmodelled table-style metadata are flattened or omitted. Table cells still receive flattened conditional formatting when read.
- Section start, title-page, even/odd header flags, page-number format/start, vertical alignment and line-numbering settings round-trip; other advanced section properties such as text direction, bidi, right-to-left gutters and document grid are not represented.
- Floating images that cannot be represented are downgraded to inline images, and merged cells are treated as ordinary cells; both leave a diagnostic in `FlowDocument.report`, so content is never dropped silently.
- DOCX layout approximates Word rather than promising line-by-line fidelity; table and header/footer fidelity is still being hardened.

## See Also

- [Architecture](../../docs/architecture.md) · [架构](../../docs/architecture.zh-CN.md)
- [Reader](../ofdbox-folio/README.md) · [Reader 中文](../ofdbox-folio/README.zh-CN.md) — how the unified reader dispatches DOCX through `read_flow` and layout.
- [ofdbox-folio-ir](../ofdbox-folio-ir) — the Flow IR, `FlowDocument` and diagnostics contracts used here.
- [ofdbox-folio-layout](../ofdbox-folio-layout) — turns the Flow IR read by this crate into Fixed IR pages.
- [ofdbox-folio](../ofdbox-folio) — the facade wiring `read_flow` + layout + `FixedDocumentSource` together.
