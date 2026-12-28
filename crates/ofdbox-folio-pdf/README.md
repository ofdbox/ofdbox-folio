English | [简体中文](README.zh-CN.md)

# ofdbox-folio-pdf

PDF read/write adapter for [`ofdbox-folio`](../../README.md): it parses PDF pages into Fixed IR and writes Fixed IR back out as PDF, with both directions driven by the shared Fixed IR.

## Public Entry Points

- `PdfDocument` implements `DocumentSource`: open with `open_path()`, `open_path_with_fonts()`, `open_bytes()` or `open_bytes_with_fonts()`, then use `page_info()`, `load_page()`, `load_attachment()`, `font_names()`, `info()` and `resources()`. Encrypted files take a user or owner password through `PdfReadOptions`.
- `write_fixed()` writes a `FixedDocument` with `PdfOptions`; `Writer` exposes the incremental path (`set_metadata()`, `add_outline()`, `add_page()`, `add_scene()`, `finish()`).
- `probe()` detects a PDF header; `PdfReadOptions` bounds page streams, image pixels and Form XObject recursion. `PdfError` is the adapter error type.

### Example

```rust
use ofdbox_folio::pdf::{PdfDocument, PdfOptions, PdfReadOptions, write_fixed};

let mut source = PdfDocument::open_path("input.pdf", PdfReadOptions::default())?;
let page = source.load_page(0)?;
let bytes = write_fixed(&fixed, &PdfOptions::default())?;
```

## Coverage

`ofdbox-folio-pdf` provides `PdfDocument` (`DocumentSource`) for reading and `write_fixed()` for writing. As with OFD, both directions are driven by the shared Fixed IR.

### Reading Coverage

Paths with line width, cap, join, miter limit and dashes (including `ExtGState` line state);
text (Identity-H and simple fonts, `ToUnicode`, text render modes including glyph clipping,
character spacing, horizontal scaling and rise); images (including CCITT G3/G4, 12/16-bit
lossless grayscale JPEG and JPEG 2000, calibrated/ICC matrix colour, color-key `/Mask` arrays
and `/SMask`/`/Mask` (including soft-mask `/Decode` mapping));
`sh` and PatternType 2 shadings: axial/radial gradients, type-1 function shadings
sampled into a 64x64 image (Type 0 sampled or Type 4 calculator functions) and, for direct `/sh`
fills and shading patterns, triangulated into a 64x64-vertex native mesh for writeback, and mesh
shadings (types 4-7, including Coons and tensor patch meshes) sampled into a 128x128
image, with meshes of up to 1,048,576 triangles (the shading extraction cap) also retained as explicit-triangle
`NativeFill::Mesh` metadata for writeback (patch meshes are retained as their
tessellated triangles), with shading
matrices, linear and concentric radial `/Extend` bounds, `/BBox` clipping for
sampled/Type 2/3 shadings and shading patterns, and sampled/stitching functions;
tiling patterns and PatternType 2 gradient patterns for fills and strokes; Lab, CalGray/CalRGB,
matrix/TRC and A2B0/A2B1/A2B2 Clut8/Clut16/lutAtoB ICCBased, Indexed, Pattern fill and PostScript or Type 0 sampled DeviceN colour spaces; inline images; Form XObjects with BBox clipping and
isolated transparency groups; nested
clipping paths; basic alpha transparency; page rotation and `/UserUnit` scaling;
info-dictionary and XMP metadata (title,
author, subject, keywords, creator, creation/modification dates with UTC offsets and
catalog or XMP language; missing Info fields fall back to `/Metadata` XMP);
outlines, attachments (including file-spec creation dates) and page labels; and
encrypted PDFs (user or owner password), URI and internal link annotations, annotation
metadata (subtype, rect, contents, author, name, appearance state, flags, color,
opacity, modified date, border width/dash, additional-action keys and normal appearance
presence), annotation
appearance streams, AcroForm document flags (`/NeedAppearances`, `/SigFlags`, `/XFA`
presence and `/CO` calculation order), document security store metadata (`/DSS`
certificate/CRL/OCSP counts, `/VRI` keys with timestamps and certificate/CRL/OCSP byte
ranges, and certificate subject/issuer/serial/validity summaries) and
field metadata (flags, tooltips, options with parallel display and export values, default value,
selected indices, default appearance, quadding, max length, additional-action keys and
widget placement/appearance state/rotation/background and border colors/caption/icon/flags) and signature
metadata (sub-filter, signed time, byte range coverage, reason, location, contact info
and DocMDP/FieldMDP permissions), optional content group and
configuration metadata, membership dictionaries (`/OCGs`, `/P`, `/VE`), group lock
state, configuration `/Order` display order, default visibility and individual group
toggles. Both visible and hidden marked content associated with an optional content group
is retained as `Element::OptionalContent`; hidden content carries `visible: false` so
renderers and text extraction skip it.
`PdfDocument` implements `DocumentSource` and provides page sizes, text layers, font names
and resource tables.

### Writing Coverage

Paths, clipping, images, gradients, transparency groups, text (embedding subsetted TrueType fonts, degrading to glyph outlines with both fill and stroke paints on failure), metadata and bookmarks. Link areas with URI or internal page targets are written as PDF link annotations; anchor targets are skipped because the PDF writer has no anchor-to-page map. `Element::OptionalContent` content is written inside optional content groups with inferred group defaults unless `FixedDocument` optional-content metadata is supplied, in which case `/ON`/`/OFF` default visibility and `/D /Locked` are emitted; hidden elements are wrapped in an `/OCMD` with `/P /AllOff` (or use their group state directly when all their groups are default-off) so default rendering keeps them hidden, and alternate configurations are written as `/Configs` entries with name, base state, ON/OFF, flat order, per-configuration `/Locked`, `/RBGroups` and `/ListMode`; the default `/D` configuration writes `/RBGroups` and `/ListMode` from `FixedDocument::optional_content_properties`. Groups with non-normal blend modes, isolation, knockout, soft masks or opacity below 1 are written as Form XObjects with `/Group` transparency attributes and ExtGState blend/mask resources; group opacity is applied with the nonstroking alpha constant on the form invocation so overlaps composite as a unit. Luminosity soft-mask `/BC` backdrops and non-identity `/TR` tables are preserved, with transfer tables written as Type 0 sampled functions. PatternType 1 tiling pattern fills are written as native `/Pattern` resources with their BBox, steps, matrix, tiling type, optional isolated group and fill alpha; unclipped tiling groups use their paint bounds, or the scene size when bounds are unknown, as the fill region. `NativeFill::Pattern` fills are written natively when clipped and either object-relative or page-relative, including reflected super-cells; `origin_offset` anchors the tile grid to page coordinates when present, and without it the pattern matrix anchors at the current user-space origin. `NativeFill::Mesh` fills (including explicit triangle lists) are written as native Type 4 Gouraud shadings with their background extension and alpha; varying vertex alpha is encoded with a DeviceGray luminosity soft mask. Page template layers are composed into the written page content because PDF has no generic template page in Fixed IR. Document attachments are embedded as `/EmbeddedFile` streams referenced by `/Filespec` entries in an `/EmbeddedFiles` name tree, preserving names, formats, sizes and creation dates; `Writer::add_attachment` supports incremental writing. Metadata writes `/CreationDate`, `/ModDate` and `/Lang`, and `PageInfo` labels are written as a `/PageLabels` number tree. Top-level `Element::Annotation` values with a subtype and positive rectangle, and annotations nested under affine (translation/scaling/rotation/skew), unclipped, opaque, normal-blend groups, are written as native PDF annotations in page `/Annots` with transformed rectangles and appearance transforms: `/Rect`, `/F`, optional text fields, colour, opacity, modification date, `/Border` width and nested dash array, and an `/AP /N` Form XObject for the appearance. Annotations without those required fields, annotations under clipping/opacity/blend/mask effects, and other nested annotation elements fall back to flattening their appearance into page content; annotation actions preserve their kind and parameters in `/A`/`/AA`, with URI/GoTo targets mapped and written back as URI/GoTo or generic action dictionaries; custom scalar and non-scalar `AnnotationElement::parameters` values (text, name, number, boolean, null, array, dictionary) are written as annotation entries; `/Next` action chains and array/dictionary action parameters are preserved. When `FixedDocument.form_fields` is supplied, the writer creates `/AcroForm` field and widget objects from that metadata, skips native `Widget` annotation elements, and generates normal appearance streams for WinAnsi text, multiline-wrapped and password-masked text, comb text fields, choice values, list boxes with selected-row highlights (including multi-select) and checkbox, radio and pushbutton widgets using a Helvetica AcroForm `/DR`; `/NeedAppearances` is omitted when every widget has a generated appearance and retained for unsupported values such as non-WinAnsi text or signature fields. JPEG and JPEG 2000 are passed through with `DCTDecode`/`JPXDecode` when they have no colour effect, and JBIG2 and CCITT fax images also pass through; a mask is written as a separate `/SMask` image, so masked pass-through images keep their encoded data and raw images keep their source colour spaces. Images that require decoding (PNG, BMP, GIF, TIFF, 12/16-bit grayscale JPEG, or any image with colour effects) are decoded, have their colour effects applied, and are embedded with `FlateDecode`; 12/16-bit grayscale JPEG samples are normalized for decoding using the SOF precision. With the `lopdf-pdf` feature, `fill_acroform` and `fill_acroform_with_password` rewrite existing PDFs with updated AcroForm values, regenerated normal appearances for text and choice widgets, generated press states for checkboxes without appearance states and radio-group state selection across existing widget `/AP /N` state dictionaries (resolving indirect state dictionaries and setting non-selected radio widgets to `Off`), clearing `/NeedAppearances`; `PdfDocument::fill_form`, `set_form_field_value` and `save_to_bytes` expose the same editing flow on an open document.

## Known Limitations

- PatternType 1 tiling patterns use `XStep`/`YStep`, clip each pattern cell to `BBox`,
  apply the pattern matrix, expand only the tiles intersecting the painted path bounds
  (or the visible page region when bounds are unavailable, mapped through the page root
  transform including crop, rotation and `UserUnit`), honor a transparency `/Group`
  `/I true` as an isolated layer and inherit the enclosing resources when `/Resources`
  is omitted. Tiling cells are stored as pattern-space templates and expanded at render time:
  `TilingType` 2 snaps each cell origin to the device pixel grid without distorting the cell,
  and `TilingType` 3 also snaps cell step vectors to whole device pixels for constant spacing;
  `TilingType` 1 keeps exact vector spacing. Expansion is capped at 4096 tiles (falling back to
  one tile at the first visible cell), and the wgpu renderer falls back to CPU for tiling
  patterns. ShadingType 1 is sampled at
  64x64 through two-input PostScript calculator and Type 0 sampled functions (1-32 bits
  per sample); mesh shadings (types 4-7) are sampled into a 128x128 image, and meshes of
  at most 1,048,576 triangles (the shading extraction cap) also retain an explicit-triangle `NativeFill::Mesh` for writeback.
  Direct Type 1 `/sh` function shadings and type-1 shading patterns also carry a 64x64-vertex
  native mesh triangulation, and mesh shading patterns retain their mesh triangles; only
  meshes above the cap remain sampled-only.
  Patch meshes (types 6-7) are preserved as tessellated triangles and written back as Type 4
  shadings rather than patch shadings.
  Linear shadings honor `/Extend` start and end bounds; concentric radial shadings
  honor all `/Extend` combinations with circle or ring paths (unbounded regions use a fixed
  large radius); non-extended non-concentric radial shadings use the convex hull of the two
  circles, one-sided non-concentric extensions whose radius decreases use the convex hull of
  the cone apex and the remaining circle, and unbounded one-sided or both-extend
  non-concentric shadings use far-circle hulls sized from the visible region (including
  apex-to-far-circle cones). Pattern fills and strokes are
  clipped to their painted paths, honor fill/stroke alpha and expand strokes using the
  current width, cap, join and dash settings.
- ExtGState blend modes and soft masks are parsed into the Fixed IR and applied by the CPU
  and tiny-skia renderers; the wgpu renderer falls back to CPU rendering for scenes
  containing non-normal blend modes, isolated groups or soft masks. Soft masks support
  `/S /Alpha` and `/S /Luminosity` groups with form `/Resources`, `/Matrix`, `/BBox`,
  `/BC` backdrops for luminosity masks, and `/TR` transfer functions sampled into a
  256-entry table (Type 0 sampled, Type 2 exponential, Type 3 stitching and Type 4
  PostScript functions); missing/invalid `/G` forms and unsupported mask values record
  an `Unsupported` diagnostic and paint without the mask. Transparency group Form XObjects
  composite as a unit: the nonstroking alpha constant at `Do` applies to the group result
  while its content starts at alpha 1, `/I true` becomes an isolated group layer, and `/K true`
  knockout groups composite each top-level element against the group's initial backdrop;
  non-isolated knockout groups are rendered from a transparent initial backdrop and then
  composited with the page.
- Colour support is approximate:
  ICC matrix/TRC RGB and gray profiles are converted through XYZ with Bradford
  adaptation for fills, strokes, shadings and images, and A2B0/A2B1/A2B2 Clut8/Clut16
  or lutAtoBType (`mAB `, including curve-only stages) LUT profiles with Lab or XYZ PCS
  are converted for up to four input channels; other LUT encodings fall back to
  `/Alternate` or component count.
  Document `/OutputIntents` destination ICC profiles are used to convert device
  colours in fill/stroke operators, raw/indexed/JPEG 2000 images and sampled,
  gradient and mesh shadings; without one, CMYK/spot colours use the simple
  device model. Output intent dictionaries and decoded destination ICC profiles are
  exposed through `DocumentInfo.output_intents`, can be copied into `FixedDocument`,
  and are written back as `/OutputIntents`; device gray/RGB/CMYK paint colors retain
  their source and write back for solid paints, gradient stops, mesh vertices and
  annotation colors. Solid path and text paints, gradient stops and mesh vertices also retain ICCBased profiles and
  Separation/DeviceN colour spaces with sampled tint transforms through Rgba and
  PDF writeback; annotation `/C` arrays still normalize to sRGB.
  Lab, CalGray/CalRGB, Indexed, Pattern fill colour spaces and
  multi-component DeviceN with Type 0 sampled or Type 4 PostScript tint transforms and
  single-component DeviceN with Type 0/2/3/4 tint transforms are supported;
  separation tints resolve through their alternate space, while DeviceN `/Attributes`
  are ignored and malformed or unsupported tint transforms fall back to gray. PostScript
  calculator functions support arithmetic (including `idiv` and `mod`), stack,
  exponential/logarithmic, trigonometric, rounding, `cvi`/`cvr` conversions,
  min/max, bitwise and comparison operators, plus braced procedures and
  `if` / `ifelse` / `exec` control flow.
- Image color-key `/Mask` arrays are applied to uncompressed or Flate-encoded sample
  streams, 8-bit grayscale, RGB and CMYK JPEG images (decoded CMYK samples in ink order),
  12/16-bit lossless grayscale JPEG images (normalized through the JPEG SOF precision), and
  8-bit JPEG 2000 images; other JPEG 2000 precisions do not have precomputed color-key masks.
- Type 3 fonts with a named base encoding and/or `/Encoding /Differences` are rendered by executing their glyph
  procedures as vector paths with the font `/Resources` when present (without text-layer entries); widths come from `/Widths` or, when absent, the leading `d0`/`d1` procedure operands; leading `d1` bounding boxes clip glyph painting; glyph clipping modes 4-7 add glyph paths to the
  clipping path (modes 4 and 7 skip painting). Type0 CID fonts in vertical writing mode
  (`Identity-V` or CMap `/WMode 1`) use `/DW2`/`/W2` vertical metrics and `/DW`/`/W`
  horizontal widths, advancing the text matrix along the vertical axis with `TJ`
  adjustments unscaled by horizontal scaling. For other fonts, text rendering modes 4-7 add glyph outlines to the
  clipping path when the font program can be outlined, otherwise the clip is skipped and
  one approximation diagnostic is recorded per page.
- URI and internal GoTo link annotations are read into `Page::links` using one area
  per `/QuadPoints` quadrilateral or the `/Rect` fallback, `/AP /N` appearance streams are rendered with `/AS` state
  selection (including Widget appearances, falling back to the inherited field `/V` or
  `Off`, and rotating widgets by `/MK /R`), annotation `/CA` constant opacity and
  appearance `/BBox` clipping, while Hidden/NoView/Invisible and optional-content-hidden annotations are skipped. Widget text, choice and button fields without a normal appearance, or when `/NeedAppearances` is true, are drawn from their inherited `/V` (falling back to `/DV`), `/DA` font/color, `/Q` alignment and `/MK` background/border using `/DR` or page fonts, with `/Ff` password masking and button state markers. AcroForm field metadata (including inherited values, default values, tooltips, mapping names, rich-text values,
  default styles, additional-action keys, widget background/border colors, captions/icons and annotation flags) and signature
  dictionaries are exposed on `DocumentInfo` (including byte-range coverage and
  `contents` bytes); detached CMS `messageDigest` values are checked against `/ByteRange`
  bytes with SHA-1/224/256/384/512 and exposed as `digest_matches`; the signer
  certificate matching the CMS issuer/serial or subjectKeyIdentifier identifier (or
  the first certificate as a fallback) has its common name, issuer common name, hex serial number and
  `notBefore`/`notAfter` validity dates exposed as `signer_common_name`,
  `signer_issuer_common_name`, `signer_serial_number`, `signer_not_before`,
  `signer_not_after`, `signer_signature_algorithm` and `signer_public_key_algorithm`
  (algorithm OIDs); signed `signingTime` and the SignerInfo signature algorithm are
  exposed as `cms_signing_time` and `cms_signature_algorithm`, and RSA PKCS#1 v1.5
  or ECDSA P-256 signatures (SHA-1/224/256/384/512) over `signedAttrs` (or, when absent,
  over the detached `/ByteRange` content)
  are verified against the matched certificate public key (from CMS or `/DSS /Certs`)
  and exposed as `cms_signature_valid`; detached CMS signatures additionally require the signed-attributes `messageDigest` to match the PDF byte-range digest; RSA and ECDSA P-256 certificate chains using CMS
  certificates plus `/DSS /Certs` are verified to a
  self-signed root and checked against the CMS `signingTime` or PDF `/M` when available,
  exposed as `signer_chain_valid`, with `signer_chain_subjects` listing chain
  common names signer-first; caller-supplied trust anchors can be checked with
  `signature_chain_valid_with_trust_anchors`; embedded `/DSS /CRLs` are
  signature-verified, checked against the signing time window and each non-root
  certificate serial in the matched chain, and exposed as `signer_crl_valid`;
  embedded `/DSS /OCSPs` basic responses are signature-verified only when signed by
  the signer issuer certificate or a responder certificate issued by it, their
  CertID hashes and serial are matched to the signer, and the signer's single-response
  thisUpdate/nextUpdate window is checked before exposing the good/revoked result as
  `signer_ocsp_valid`. Current-time checks without a signing time, public-key algorithms
  other than RSA and ECDSA P-256, external revocation sources, and AcroForm
  appearances beyond simple text/choice/button widgets are not implemented. Optional content groups honor the default
  configuration's flat `/ON`, `/OFF` and `/BaseState` visibility (group lock state is read
  from the default configuration dictionary's `/Locked` array, with the legacy top-level
  location as a fallback) and expose group names and default visibility on `DocumentInfo`;
  alternate configurations are exposed as metadata on `DocumentInfo` and selectable through
  the hayro document API; optional-content membership dictionaries (`/OCGs`, `/P`, `/VE`)
  are evaluated and individual group visibility can be toggled through the hayro document
  API, but viewer UI toggles are not exposed. Hidden marked content is retained in Fixed IR
  with `visible: false` and written back as an `/AllOff` membership dictionary so default
  rendering remains hidden, unless its groups are default-off (supplied or inferred). When
  `FixedDocument` (or `Writer::set_optional_content_metadata`) supplies
  `optional_content_groups` and `optional_content_configurations`, the writer emits default
  `/ON`/`/OFF` visibility, `/D /Locked`, `/RBGroups`, `/ListMode`, OCG `/Intent`
  arrays, and alternate `/Configs` entries (name, base state, ON/OFF, flat order and
  per-configuration `/Locked`, `/RBGroups`, `/ListMode`), and hidden content on default-off groups
  uses its group state directly. Groups missing from supplied metadata are inferred from
  content: visible content makes a group default-on, hidden-only content makes it
  default-off (so toggling the group on reveals that content), and a group shared by
  visible and hidden content stays default-on with `/AllOff` for the hidden part.
  `/RBGroups` and `/ListMode` are represented on
  `FixedDocument::optional_content_properties` and on each alternate
  configuration and round-trip through the hayro reader and the PDF writer;
  OCG `/Intent` arrays and the common `/Usage` entries (creator, language,
  export, print, view, user and page-element), `/Usage /Zoom` and
  `/CreatorInfo` entries (including nested arrays, dictionaries and null) also round-trip.
  `DocumentSource::load_fixed_document`, `Document::load_fixed_document` and the
  inherent `HayroPdfDocument::load_fixed_document` / `PdfDocument::load_fixed_document`
  methods load every page and copy document metadata, outline, attachment bytes,
  form metadata, signatures, optional-content metadata, output intents,
  annotation metadata and referenced fonts/images into one `FixedDocument`. The
  hayro backend supplies annotation, form, OCG and signature metadata; the legacy
  `lopdf` backend collects pages, metadata, attachments, output intents and
  referenced resources.
- The PDF writer emits non-normal blend modes, isolated groups, knockout groups, soft masks
  and group opacity as Form XObjects. Group opacity uses the nonstroking alpha constant at
  the form invocation rather than distributing it to child paints.
- Native tiling pattern output covers `TilingElement` fills with a surrounding clip path and
  clipped `NativeFill::Pattern` fills, including reflected super-cells and page-relative
  patterns that carry an `origin_offset` (the OFD reader records the negative object boundary
  offset and the writer folds it into the pattern matrix). Native mesh output covers
  `NativeFill::Mesh` fills with uniform or varying vertex alpha, including explicit triangle
  lists; varying alpha is encoded by a DeviceGray luminosity soft mask. Unclipped tiling groups
  and page-relative `NativeFill::Pattern` fills without an origin offset are written from
  their approximation children rather than as native resources.
- Page labels follow `/PageLabels` number trees (`/Nums` and `/Kids`); the writer emits explicit
  page labels as `/P` entries and resets unlabeled ranges to `/S /D` physical numbering.
- Raw CCITT fax streams captured by the hayro reader retain their original bytes plus
  `Columns`, `Rows`, `K`, `BlackIs1`, decode/alignment/end-of-block flags and
  `/DamagedRowsBeforeError`; the writer emits them with `/CCITTFaxDecode`, while images with
  masks or colour effects still decode and re-encode. The reader also retains decoded sample bytes
  and their source colour space for generic images without masks or effects, so the writer can
  emit device, ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB images as raw
  Flate images instead of re-encoding sRGB pixels. JPEG is passed through with `DCTDecode`;
  Adobe APP14 CMYK/YCCK JPEGs use `/DeviceCMYK` plus `/Decode [1 0 1 0 1 0 1 0]`, while
  non-Adobe four-component JPEGs keep their bytes without that Decode array. Unmasked
  JBIG2 image XObjects pass through with `/JBIG2Decode` and `/BitsPerComponent 1`;
  external `/JBIG2Globals` are not retained. 16-bit grayscale JPEGs and
  effect-bearing images still normalize to sRGB. The
  lopdf reader still decodes CCITT to PNG without retaining the raw stream. TIFF resources are
  decoded and embedded as Flate images.
- An `/Encrypt` inlined directly in the trailer is first rewritten as an indirect object
  and forces an xref rebuild, so opening large encrypted files is noticeably slower the
  first time.

## See Also

- [Architecture](../../docs/architecture.md) · [架构](../../docs/architecture.zh-CN.md)
- [ofdbox-folio-ir](../ofdbox-folio-ir) — the Fixed IR, `DocumentSource` and resource contracts used here.
- [ofdbox-folio-ofd](../ofdbox-folio-ofd) — the other fixed-layout adapter, writing from the same Fixed IR.
- [ofdbox-folio-render](../ofdbox-folio-render) — rasterizes the pages this crate reads.
