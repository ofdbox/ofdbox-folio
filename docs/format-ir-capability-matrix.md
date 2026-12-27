# Format and IR capability matrix

This is the baseline inventory for the format and IR work. It records what each adapter reads into
IR, renders, and writes back, and where coverage is approximate. Update it when a capability lands.

Status terms:

- **Yes**: covered by the reader, renderer, or writer named in the column.
- **Partial**: covered with documented limits.
- **No**: not implemented or deliberately not preserved.
- **N/A**: the format has no equivalent feature.

## Format flows

| Format | Reader output | Render | Writer input | Primary automated coverage |
| --- | --- | --- | --- | --- |
| OFD | Fixed IR, lazy pages | CPU, tiny-skia, wgpu | Fixed IR → OFD | `ofdbox-folio-ofd` unit and integration tests, `ofdbox-folio-render` tests |
| PDF | Fixed IR, lazy pages | CPU, tiny-skia, wgpu | Fixed IR → PDF; existing-PDF AcroForm fill with `lopdf-pdf` | `ofdbox-folio-pdf/tests/hayro_pdf.rs`, `pdf.rs`, renderer tests |
| PPTX | Composed IR → Fixed IR, eager | CPU, tiny-skia, wgpu | Fixed IR → PPTX (paths, text boxes and images; unsupported group/image state flattened or omitted with downgrade diagnostics) | `ofdbox-folio-pptx/tests/pptx.rs`, `writer.rs`, `ofdbox-folio/tests/pptx.rs` |
| DOCX | Flow IR → layout → Fixed IR, eager | CPU, tiny-skia, wgpu | Flow IR → DOCX | `ofdbox-folio-docx/tests/docx.rs`, `writer.rs`, layout tests |
| Markdown | Flow IR → layout → Fixed IR | CPU, tiny-skia, wgpu | None | layout and facade tests |

OFD and PDF are the fixed-layout readers; OFD, PDF and PPTX have fixed-layout writers. PPTX reading resolves
layouts, masters, and themes into slide content; DOCX reading produces Flow IR and pages are laid out
once when opened. The PPTX writer consumes Fixed IR pages: paths become DrawingML custom geometry,
text becomes editable text boxes, and images are embedded as media. Group clips, masks, blend modes,
isolation, knockout, tiling/native fills, shadows, image masks/colour effects, annotations, page
links, the outline and attachments are flattened or omitted and reported as downgrade diagnostics;
paints are written as sRGB without ICC/spot/CMYK preservation, gradients are approximated, and every
slide uses the first page's dimensions.

## IR capability usage

| IR capability | OFD | PDF | PPTX | DOCX |
| --- | --- | --- | --- | --- |
| `TemplateLayer` | Yes: referenced template pages become `Page.templates`, and the writer emits `TemplatePage` entries | Partial: Form XObjects render into page content but are not exposed as template layers; `Page.templates` are composed into the written page content | Partial: layouts and masters are resolved into slide content, not template layers | N/A |
| `TilingElement` / pattern fills | Yes: native `Pattern` read and write | Partial: PatternType 1 is expanded into `TilingElement`; the writer emits native PatternType 1 patterns for clipped `TilingElement` fills and for clipped `NativeFill::Pattern` fills, including reflected super-cells and page-relative patterns with or without an `origin_offset` recorded by the OFD reader, preserving steps, matrix, tiling type, isolation and fill alpha. Unclipped tiling groups remain approximate | Partial: known DrawingML preset pattern fills are expanded into clipped tiled vector geometry with foreground/background colours (density and confetti presets are simplified, and unknown presets or oversized fills fall back to a blended solid colour) | N/A |
| `NativeFill::Mesh` / mesh fills | Yes: native mesh read and write | Partial: direct `/sh` mesh shadings (types 4-7) retain up to 1,048,576 triangles (the shading extraction cap) as explicit-triangle `NativeFill::Mesh` for writeback while rendering from sampled children; meshes above the cap remain sampled; direct Type 1 `/sh` function shadings and type-1 shading patterns triangulate a 64x64-vertex native mesh, and mesh shading patterns retain their mesh triangles. The writer emits native Type 4 Gouraud shadings for `NativeFill::Mesh` fills with a clip path, using a DeviceGray luminosity soft mask for varying vertex alpha | No | N/A |
| Blend modes, soft masks, knockout and isolated groups | Partial: OFD has no blend mode, soft mask, isolation or knockout group state; the writer emits group opacity as a `CompositeObject` with its own alpha (overlapping children composite as a unit), distributes clipping to children, and bakes shadows as silhouettes with a 3x3 translucent-layer blur approximation. `OfdWriteOptions::unsupported_group_policy` can instead rasterize pages containing those effects through the CPU renderer, skipping pages with annotations | Yes (read/render/write): parsed into Fixed IR; GPU, CPU and tiny-skia render them, with the GPU compositing layers, blend modes, masks, shadows, tiling, knockout groups and nested clips in shader/render passes. Non-isolated backdrop semantics are honored in tiny-skia and GPU (including knockout groups); CPU inherits the backdrop for clip-only groups and layered groups through snapshots, including nested non-isolated groups opened inside tiling or shadow sub-renders and excluding layers opened outside those sub-renders; `supports_isolated_groups()` returns true. The PDF writer emits non-normal blend modes, isolated groups, knockout groups, soft masks and group opacity as Form XObjects with transparency `/Group` attributes and ExtGState resources; luminosity `/BC` backdrops and `/TR` transfer tables are preserved, and group opacity uses the nonstroking alpha constant at form invocation | Partial: shape fill and line transparency; full group state is not modelled | N/A |
| `AnnotationInfo` | Partial: page annotations are `Element::Annotation` values with metadata, parameters and local appearance; renderers, PDF export and OFD writeback use them; `DocumentInfo.annotations` exposes the same metadata including parameters and actions retained from PDF `/A`/`/AA` and OFD appearance-object actions, with URI/GoTo targets mapped and other PDF action kinds keeping their parameters | Yes (read): metadata, appearance selection, link areas and widget drawing; link areas with URI or internal-page targets, top-level `Element::Annotation` values and annotations nested under translation-only unclipped groups are written back as native annotations with `/AP` appearance forms, URI/GoTo or generic `/A`/`/AA` actions with `/Next` chains and custom scalar parameters, while anchor targets are skipped, nested annotations under other transforms/effects flatten, and non-scalar annotation parameters are not translated | No | No |
| Form fields | N/A: OFD has no AcroForm equivalent | Yes (read): field metadata and widget appearances; existing-PDF writeback through `fill_acroform` with `lopdf-pdf`, including text/choice appearances, checkbox press states and radio-group state selection over existing `/AP /N` dictionaries; Fixed IR writer creates `/AcroForm` field and widget annotations from `FixedDocument.form_fields` metadata and generates simple Helvetica/WinAnsi normal appearances for ASCII text/choice values and checkbox, radio and pushbutton widgets, clearing `/NeedAppearances` when all widgets are covered and retaining it for non-ASCII or signature fields | No | No |
| Signatures | Partial: `DocumentInfo.signatures` exposes signature ID, provider, type, method, signing time, references, stamp annotations, seal location, referenced seal file bytes and `SignedValue` bytes; format-specific fields use `SignatureInfo::attributes`. Rewriting the package invalidates existing signatures; the OFD writer re-emits the signature index, description metadata, signed-value payloads and seal files, and `sign_package`/`write_signed_fixed` can add new signatures through a `SignedValueProducer` (SM2 producer re-exported) with stamp appearances, but not verify existing signatures | Partial: metadata, CMS digest checks, RSA/ECDSA P-256 CMS and certificate-chain checks, and embedded DSS CRL/OCSP checks; general signing and writeback are not implemented | No | No |
| Optional content groups | N/A | Partial: `Element::OptionalContent` retains group names and default visibility for both visible and hidden marked content; renderers and text extraction skip hidden elements. `FixedDocument` carries OCG group metadata (default visibility, lock state) and alternate configurations; the PDF writer emits default `/ON`/`/OFF`, `/D /Locked`, `/RBGroups`, `/ListMode` and `/Configs` entries including per-configuration `/Locked`, `/RBGroups` and `/ListMode` when metadata is supplied, inferring hidden-only group defaults from content and using `/AllOff` membership dictionaries for hidden content shared with visible content otherwise. OCG metadata can be copied into `FixedDocument` with `DocumentSource::import_optional_content_metadata`; a complete PDF-to-`FixedDocument` conversion remains open. OCG `/Intent` arrays and `/Usage` entries (creator info including scalar/array/dictionary/null extras, Zoom, language, export, print, view, user and page-element) round-trip; a complete PDF-to-FixedDocument conversion remains open | No | No |
| ICC, CMYK and spot colour | Partial: the reader resolves colour spaces for rendering; the writer emits RGB | Partial: the reader converts ICC/CMYK/spot colours and output intents for rendering; document-level output intent metadata and destination ICC profiles round-trip, and device gray/RGB/CMYK paint sources round-trip through Rgba/PDF writeback for solid paints, gradient stops, mesh vertices and annotation colors, and solid path/text paints also retain ICCBased profiles and Separation/DeviceN colour spaces with sampled tint transforms; pass-through non-CMYK JPEG images retain ICCBased, Separation and DeviceN source color spaces, and decoded images without masks or effects retain device, ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB colour spaces through raw sample writeback; images with masks or effects, JBIG2/JPEG 2000 images, 16-bit grayscale JPEGs, CMYK JPEG writeback and ICC/spot colours in gradients, meshes and annotations still normalize to RGB | Partial: theme colours resolve to RGB | Partial: theme colours resolve to RGB |

## Planned-capability coverage

The capability plan is tracked in [development-plan.md](development-plan.md). This table maps the
prioritized format/IR items to the current code.

| Plan item | Current state |
| --- | --- |
| P0: capability matrix and regression baseline | This document; existing format tests; in-memory OFD template roundtrip test |
| P1: OFD template layers | Preserved by the reader as `Page.templates`, composed by `Page::composed_scene`, and written back as OFD template pages; nested references are flattened inside the referenced template scene |
| P1: OFD annotations, forms and signatures | Annotation metadata, parameters and local appearance round-trip as `Element::Annotation`; OFD signature metadata is exposed through `DocumentInfo.signatures` and `SignatureInfo::attributes`. PDF writeback covers top-level annotations and nested annotations under unclipped affine (translation/scaling/rotation/skew), opaque, normal-blend groups as native `/Annots` with `/AP` forms and transformed rectangles; annotation actions (URI/GoTo targets plus other PDF action kinds with parameters and `/Next` chains) and scalar/non-scalar annotation parameters now round-trip, including action-only OFD annotations; OFD page and object URI/Goto actions are exposed as `Page.links` link areas, while other action kinds/events, OFD non-scalar parameters and annotation placement under clipping/opacity/blend/mask effects remain open; `DocumentSource::load_fixed_document` loads complete metadata, pages and attachments; OFD forms are not represented, while OFD signature metadata, signed-value payloads and seal files are re-emitted even though rewriting invalidates cryptographic signatures; new OFD signatures can be added through `sign_package`/`write_signed_fixed` |
| P1: optional content group metadata and visibility | PDF visible and hidden content-to-group membership is retained as `Element::OptionalContent` with a `visible` flag; renderers and text extraction skip hidden elements. `FixedDocument` carries group metadata (default visibility, lock state) and alternate configurations, which the writer emits as default `/ON`/`/OFF`, `/D /Locked`, `/RBGroups`, `/ListMode` and `/Configs` entries including per-configuration `/Locked`, `/RBGroups` and `/ListMode`; without metadata it infers hidden-only group defaults from content and still emits `/AllOff` membership for hidden content whose groups also control visible content. OCG `/Intent` arrays and `/Usage` entries including Zoom and scalar/array/dictionary/null creator-info extras round-trip, while `DocumentSource::import_optional_content_metadata` can copy OCG metadata into a `FixedDocument`; OFD has no OCG equivalent |
| P1: transparency group attributes | PDF read/render and writeback for non-normal blend modes, isolation, knockout, soft masks and group opacity are covered; group opacity uses the nonstroking alpha constant on a transparency-group form so overlaps composite as a unit; OFD has no blend mode, soft mask, isolation or knockout group state, but writes group opacity as a `CompositeObject` with its own alpha and distributes clipping to children |
| P2: PDF tiling/mesh native IR and cross-format `NativeFill` | PDF tiling is represented as an expanded `TilingElement` and clipped fills plus unclipped tiling groups (using paint bounds or scene size) are written back as native PatternType 1 patterns; clipped `NativeFill::Pattern` fills, including reflected patterns and page-relative patterns with or without an `origin_offset`, also convert to native super-cell patterns, and `NativeFill::Mesh` fills are written as native Type 4 Gouraud shadings, with varying alpha using a DeviceGray luminosity soft mask. Direct `/sh` mesh shadings and mesh shading patterns retain up to 1,048,576 triangles (the shading extraction cap) as explicit-triangle `NativeFill::Mesh` with sampled rendering children, and direct Type 1 `/sh` plus type-1 shading patterns retain 64x64-vertex native meshes; meshes above the cap remain sampled |
| P2: PPTX pattern fills | Known presets expand into clipped tiled vector geometry; density/confetti motifs are simplified and unknown presets or oversized fills use a blended solid colour |
| P3: PPTX effects, charts and tables | Charts and tables are typeset; shape inner shadows, glows, reflections and soft edges are approximated with composed layers (filled-shape glows use a zero-offset blurred shadow, reflections use four clipped fade bands, and inner shadows combine an offset even-odd crescent with four clipped inner-edge stroke layers for blur); text glows are approximated as a zero-offset shadow, text reflections use four mirrored fade bands, and text inner shadows/soft edges are not drawn; known preset pattern fills are expanded into clipped tiled vector geometry, with simplified density/confetti motifs and a blended-solid fallback for unknown presets or oversized fills; tables other than the built-in Medium Style 2 - Accent 1 use a plain grid |
| P3: PDF residuals and DOCX layout fidelity | PDF residuals are tracked in the PDF adapter notes; DOCX layout remains approximate |
| P4: AcroForm and signatures | Existing-PDF AcroForm filling, Fixed IR AcroForm field/widget creation with simple generated text/choice/button appearances, RSA/ECDSA P-256 CMS verification, and new OFD signatures through `sign_package`/`write_signed_fixed` with a `SignedValueProducer` are present; PDF/Fixed IR signing, broader signature algorithms, external revocation and full CAdES/RFC 3161 coverage are open |
| P5: colour management | Reader-side colour conversion exists for PDF; document-level output intent metadata and destination ICC profiles round-trip, and device gray/RGB/CMYK paint sources round-trip through Rgba/PDF writeback for solid paints, gradient stops, mesh vertices and annotation colors, and solid path/text paints also retain ICCBased profiles and Separation/DeviceN colour spaces with sampled tint transforms; pass-through non-CMYK JPEG images retain ICCBased, Separation and DeviceN source color spaces, and decoded images without masks or effects retain device, ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB colour spaces through raw sample writeback; images with masks or effects, JBIG2/JPEG 2000 images, 16-bit grayscale JPEGs, CMYK JPEG writeback and ICC/spot colours in gradients, meshes and annotations still normalize to RGB |
| P6: PPTX writeback | Fixed IR pages are written as slides: paths become DrawingML custom geometry, text becomes editable text boxes, images are embedded as PNG/JPEG/GIF/BMP/TIFF media, transforms and paint alpha are preserved, and solid paints plus approximated linear/radial gradients are written. Group clips, masks, blend modes, isolation, knockout, tiling/native fills and shadows, image masks/colour effects, annotations, page links, the outline and attachments are flattened or omitted and reported as downgrade diagnostics; even-odd path fills become nonzero, text layout is reflowed by PowerPoint, sRGB is the only paint space, and all slides use the first page's dimensions |

## Fixtures and roundtrip tests

Most tests build minimal OFD, PDF, DOCX or PPTX packages in memory, so the repository does not need
large binary fixtures and tests stay deterministic. The template work added an in-memory OFD
writer/reader roundtrip test in `crates/ofdbox-folio-ofd/src/writer.rs`; it checks that a referenced
template becomes a `TemplatePage`, a page template reference, and a `Page.templates` layer after
reading, while the page body is not duplicated. Annotation coverage adds an OFD writer/reader
roundtrip test for metadata, parameters and appearance (including `DocumentInfo` parameters), reader tests for annotation elements and
PageID fallback, and renderer/PDF tests for annotation appearance placement. OFD signature coverage
adds a reader test for the signature index, provider, references, stamp annotations and
`SignedValue` bytes. Optional content adds PDF writer/reader tests for single-group and membership
content, visibility toggling, `/RBGroups`/`/ListMode` metadata round-trips, `/Intent` arrays, `/Usage` entries including Zoom and scalar creator extras, and OFD flattening of optional content. Transparency coverage adds
PDF writer/reader tests for non-normal blend modes, isolated and knockout groups, nested Form
XObject bounds, and alpha/luminosity soft masks. Tiling pattern coverage adds PDF
reader/writer/reader tests for native PatternType 1 output, pattern parameters, isolation,
image-backed cells, rendering, fill alpha and unclipped tiling groups using their paint bounds. `NativeFill` pattern coverage adds writer tests for
native object-relative and page-relative (with or without origin offset) pattern output, reflected super-cells,
alpha composition, and native fallback behavior. Annotation coverage adds nested translation and scaled/affine placement, structured parameter round-trips, flattening fallback for clipped/effect annotations, and the existing top-level metadata/AP checks. Mesh coverage adds writer tests for Type 4 output, retention of a lattice mesh above the former 65,536-triangle cap, triangle-ribbon and lattice triangulation, rounded background extension, alpha composition, and
fallback for varying vertex alpha.

Synthetic in-repo fixtures cover OFD template layers, OFD annotation actions, signed OFD metadata,
hidden OCG content and alpha soft-masked PDFs, plus Fixed-IR-to-PPTX writer roundtrips through the
PPTX reader (paths, text, images, multiple slides, deterministic output and downgrade reports).
Third-party fixtures add an OFD template package,
an OFD package with real annotation actions, a signed OFD package and a two-page soft-masked PDF;
the OFD template and signed fixtures also run read/write/read checks.

## Verification

Run the workspace suite before changing this baseline:

```text
cargo test --workspace --locked
```

Feature-specific renderer checks are part of CI. See `.github/workflows/ci.yml` for the exact wgpu,
tiny-skia, documentation, MSRV and package commands.
