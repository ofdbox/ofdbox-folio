# Changelog

All notable changes to this workspace are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.0.2] - 2026-12-13

The first release with the standalone `hayro-syntax` backend next to the `lopdf` one, and the
first where a password-protected document opens in both.

### Added

- **PDF**: draw text set in a bare CFF program (`/Type1C`, `/CIDFontType0C`) by wrapping it into a
  minimal OpenType font with the declared widths, instead of dropping the run.
- **PDF**: keep `/ToUnicode` mappings that spell several characters (ligatures) and use the wrapped
  CFF encoding, so "affected" no longer renders as "ai ected".
- **PDF**: resolve a glyph through the font's glyph names when neither a character nor a code
  identifies it, and again through the `/Encoding` glyph names, which survive a switch to a
  substitute face.
- **PDF**: evaluate PostScript calculator tint transforms, sample Separation/DeviceN tint
  transforms, paint tiling patterns and shadings, and resolve indirect image colour spaces.
- **PDF**: choose the reader per document (`set_pdf_backend`) without an environment variable, and
  make the `lopdf` reader an optional feature — a `hayro`-only build is now possible.
- **Render**: wgpu backend with tile caching, plus a threaded render service.
- **Reader**: contracts for tile requests, page previews and outlines.
- **Formats**: DOCX and Markdown frontends.

### Fixed

- **PDF**: password-protected documents open in the `hayro` reader too; its password was never
  passed, so every encrypted file was rejected with `Decryption(PasswordProtected)`.
- **PDF**: opening by path kept the font provider, so documents whose fonts are not embedded no
  longer lose their whole body text — previously the memory-mapped path built the document
  without one.
- **PDF**: a glyph index past the end of the font no longer crashes the process in the outline
  reader; the id is clamped to the character glyph or `.notdef`.
- **PDF**: selecting a font that cannot be loaded clears it instead of drawing the run with the
  previous font's glyphs and the new font's widths.
- **PDF**: the missing-font diagnostic names the `/BaseFont`, so a caller can report which family
  is absent.
- **PDF**: pick the fax parameters from the `/DecodeParms` array, hand the payload to the CCITT and
  JPEG 2000 decoders, decode JPEG 2000 soft masks, and stop inverting Adobe CMYK JPEGs.
- **PDF**: roll the PostScript stack in the right direction, read the image codec from the last
  filter in the chain, and paint stencil masks where the sample is zero.
- **Render**: image tiers, soft masks and CMYK handling; several fixes to tile scheduling and
  device-pixel sizing.
- **Layout**: line metrics, font fallback and missing-glyph accounting.
- **CI**: the tree passes `cargo fmt --all --check` and `cargo clippy --all-targets -- -D warnings`
  for both PDF feature sets.

### Notes

- The optional `hayro-syntax` backend raises the MSRV; the `lopdf`-only build keeps the lower one.
- `ofdbox-folio-markdown` is now published alongside the other crates.

## [0.0.1]

Initial publish of the workspace: IR, layout, render, OFD/PDF adapters and the `ofdbox-folio`
facade.

[0.0.2]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.0.2
[0.0.1]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.0.1
