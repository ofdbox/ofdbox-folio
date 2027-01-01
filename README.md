English | [简体中文](README.zh-CN.md)

# ofdbox-folio

OFDBox Folio is a page-centric multi-format document engine: it reads OFD, PDF, DOCX and PPTX, unifies them into Flow IR / Composed IR / Fixed IR, and handles layout, rendering and writing.

## Features

- Open OFD, PDF, DOCX and PPTX through one reader: OFD/PDF load pages on demand, DOCX is read into Flow IR and laid out eagerly, and PPTX is composed into slides (layout, master and theme resolved) and typeset eagerly.
- Import Markdown into Flow IR (headings, emphasis, links, lists, code blocks, tables and images) and export it through the same layout and OFD/PDF writers.
- Import a restricted LaTeX document subset (document-class/paper/size options, font package/fontspec family selection, class-scaled title and heading sizes, standard inline size and shape declarations, sectsty per-level heading styles, the style portion of `titleformat`, NFSS font size/family switches and an approximate small-caps mode, standard color commands and definitions, table row/cell backgrounds and basic `tcolorbox`/`mdframed`/`framed` boxes, common `titlesec` heading options, `fancyhdr` page headers/footers with rules, running marks, even/odd slots, H/F area filters and first-page styles, class paragraph indentation and spacing with preamble `\parindent`/`\parskip` overrides and `\noindent`, `geometry`/`fullpage` margins, beamer frame pagination, headings, paragraphs, emphasis, common text symbols and logos, common diacritics, common inline box commands, display-math environments embedded after paragraph text, nested lists with label options, local `multicols`/`multicols*` column regions, quotes, verbatim, tables with column widths/rules/`\multicolumn`/`\multirow` and `tabularx`/`longtable`, the `calendar.sty` seven-column calendar environment, local raster/PDF images with sizing, path, crop and page options, numbered captions, subfigures and captionof, side-by-side `minipage` rows and `wrapfigure`/`wraptable` approximations, `\label`/`\ref`/`\eqref`, footnotes, title/TOC, `\today`, simple `\newcommand` macros and recursive `\input`/`\include` files) into Flow IR. Inline and display formulas are kept as math source in `MathRun` and laid out by the RaTeX-backed math subsystem into vector paths; malformed formulas fall back to source text with a diagnostic.
- Build Flow IR with one creation API: write DOCX directly, or write OFD/PDF/PPTX/bitmaps from Fixed IR after layout.
- DOCX writeback preserves native list numbering, named paragraph/character and table styles, section start and first-page/even-page header modes, and table style IDs, and writes local column regions as continuous sections; the reader maps section, style and numbering constructs into Flow IR.
- Fixed IR as the unified read model: lazy pages, text selection/search, page cache, incremental rendering.
- Wrap any laid-out `FixedDocument` back into the reader (`FixedDocumentSource`) to reuse caching, selection and search.
- Convert a complete source into one `FixedDocument` with `Document::load_fixed_document` / `DocumentSource::load_fixed_document`, preserving pages, metadata, attachments, forms, signatures, optional content, output intents, annotation metadata and referenced resources.
- Deterministic output for the same input, font bytes and engine version.
- CPU renderer plus optional GPU (wgpu 27/30) and tiny-skia backends; the GPU backend is selected at build time with `gpu27` / `gpu30`.
- Default `hayro-syntax` PDF reader: a lazy, low-memory backend that renders through the same Fixed IR and reads outlines and attachments. It requires **Rust 1.92**. The legacy `lopdf` reader stays available as the opt-in `lopdf-pdf` feature.
- OFD/PDF writers with font subsetting.

The engine is organized around a single flow:

```text
Creation API ───┐
                ├──► Flow IR ──────► DOCX write
DOCX read ──────┘       │
                        │ layout (one-way)
                        ▼
                    Fixed IR ─────┬──► bitmap rendering
                        ▲         ├──► OFD write
                        │         ├──► PDF write
                        │         └──► PPTX write
                        │
OFD / PDF read ─────────┘
```

Flow IR is the semantic, editable model (twips, no absolute coordinates); Fixed IR is the immutable, cacheable page model (millimetres, origin top-left, y down). Layout is the only downward path; OFD/PDF reading bypasses it, and DOCX writing consumes Flow IR directly. OFD, PDF and PPTX writing consume Fixed IR.

## Architecture

```text
ofdbox-folio                façade: format probing, Reader, creation API, convenience conversion
├─ ofdbox-folio-ofd        OFD read/write        → ofdbox-core
├─ ofdbox-folio-pdf        PDF read/write        → hayro-syntax (lopdf opt-in)
├─ ofdbox-folio-docx       DOCX read/write       → zip + quick-xml
├─ ofdbox-folio-pptx       PPTX read/write       → zip + quick-xml
├─ ofdbox-folio-markdown   Markdown → Flow IR
├─ ofdbox-folio-latex      restricted LaTeX → Flow IR
├─ ofdbox-folio-math       RaTeX-backed math layout → Fixed IR paths
├─ ofdbox-folio-layout     Flow → Fixed, one-way layout
├─ ofdbox-folio-render     Fixed → bitmap, CPU/GPU rendering and caching
└─ ofdbox-folio-ir         Flow IR, Fixed IR, geometry, resources, text layer, Reader contracts
```

Format adapters, layout and rendering depend on `ofdbox-folio-ir`; `ofdbox-folio-ir` depends on no format library or rendering backend.

Details: [architecture](docs/architecture.md) · [facade & reader](crates/ofdbox-folio/README.md) · [IR](crates/ofdbox-folio-ir/README.md) · [layout](crates/ofdbox-folio-layout/README.md) · [LaTeX](crates/ofdbox-folio-latex/README.md) · [math](crates/ofdbox-folio-math/README.md) · [OFD](crates/ofdbox-folio-ofd/README.md) · [PDF](crates/ofdbox-folio-pdf/README.md) · [DOCX](crates/ofdbox-folio-docx/README.md) · [render](crates/ofdbox-folio-render/README.md).

## Quick Start

```bash
cargo test --workspace
```

Read a page (OFD, PDF and DOCX use the same API):

```rust
use ofdbox_folio::{Document, OpenOptions};

let mut document = Document::open_path("input.ofd", OpenOptions::default())?;
let page = document.page(0)?;

// DOCX is read into Flow IR and laid out on open.
let mut document = Document::open_path("input.docx", OpenOptions::default())?;
```

Build Flow IR and write DOCX, or lay it out and write OFD:

```rust
use ofdbox_folio::{
    docx::{DocxWriteOptions, write_flow},
    ir::{Block, FlowDocument, Inline, ParaStyle, Paragraph, TextRun, TextStyle},
    layout::layout,
    ofd::{OfdWriteOptions, write_fixed},
};

let mut flow = FlowDocument::new(Default::default());
let mut paragraph = Paragraph::new(ParaStyle::default());
paragraph.runs.push(Inline::Text(TextRun::new("Hello, world", TextStyle::default())));
flow.push(Block::Paragraph(paragraph));

let docx = write_flow(&flow, &DocxWriteOptions::default())?;

let mut fonts = MyFontProvider::new();
let fixed = layout(&flow, &mut fonts)?;
let ofd = write_fixed(&fixed, &OfdWriteOptions::default())?;
```

Render or convert from the command line:

```bash
cargo run -p ofdbox-folio --example ofd_to_png -- input.ofd output.png 0 96
cargo run -p ofdbox-folio --example docx_to_ofd -- input.docx output.ofd
```

## Guarantees & Limits

- One-way: only Flow → Fixed; Fixed IR keeps no back-references to Flow.
- Format-neutral: OFD/PDF/DOCX types never appear in IR, layout or rendering interfaces.
- Immutable pages: a `Page` is cacheable and shareable; OFD/PDF documents are not fully built on open (DOCX and PPTX are laid out eagerly). On native targets, the optional `threaded` feature adds `PageLoader`, a worker that owns the `Document` and returns `Arc<Page>` values for cancellable requests and prefetches; `open_path`, `open_bytes`, `PageLoaderOptions` and `prefetch_around` cover the common open/prefetch workflows.
- Units: Flow uses twips, Fixed uses millimetres, origin top-left, y down.
- Determinism: no clock, randomness or environment reads; same input + fonts + options + version → identical output.
- Failures are returned as errors or recorded as diagnostics; parsers do not panic on untrusted input, with deterministic mutation smoke tests for OFD/PDF fixtures and generated DOCX/PPTX packages.

Known limits:

- OFD without embedded fonts needs a caller-provided `FontProvider`; otherwise text is kept in the text layer but not drawn.
- OFD annotations round-trip metadata, parameters and appearance through `Element::Annotation`, and `DocumentInfo.annotations` exposes the same metadata including parameters; OFD signature metadata is exposed through `DocumentInfo.signatures`; annotation actions are retained as `AnnotationInfo.actions`: URI/Goto targets are mapped, other PDF action kinds and `/Next` chains keep their parameters and write back as action dictionaries, action-only OFD annotations use a zero-size carrier object, and nested annotations inside unclipped affine (translation/scaling/rotation/skew), opaque, normal-blend groups are written natively with transformed rectangles/appearances; PDF annotation parameters preserve scalar and non-scalar values through PDF writeback; `DocumentSource::load_fixed_document` loads metadata, all pages and attachment bytes; OFD page and object URI/Goto actions are exposed as `Page.links` link areas (other action kinds and event metadata are not preserved), and non-scalar OFD annotation parameters are not preserved; OFD signature metadata, signed-value payloads and referenced seal files are re-emitted, and `sign_package`/`write_signed_fixed` can add new OFD signatures through a `SignedValueProducer` (including the re-exported `Sm2SignedDataProducer`), but rewriting an OFD package invalidates its existing cryptographic signatures. `DocumentSource::load_fixed_document` converts every page plus document metadata, outline, attachments, form metadata, signatures, optional-content metadata, output intents, annotation metadata and referenced fonts/images into one `FixedDocument`; `Document::load_fixed_document` exposes the same conversion through the facade.
- PDF forms: `FixedDocument.form_fields` and `.acroform` metadata can be copied from a source with `DocumentSource::import_form_metadata`; the PDF writer emits `/AcroForm` field and widget objects from that metadata, generating `/AP` normal appearance streams for WinAnsi text, multiline-wrapped and password-masked text, comb text fields, choice values and list boxes (including multi-select highlights) plus checkbox, radio and pushbutton widgets with a Helvetica AcroForm `/DR`; it clears `/NeedAppearances` when every widget has a generated appearance and keeps it for unsupported values (for example non-WinAnsi text or signature fields), skipping native `Widget` annotation elements while form metadata is supplied.
- PDF colour management: document `/OutputIntents` dictionaries, including their text fields and destination ICC profiles, are exposed through `DocumentInfo.output_intents`, can be copied into a `FixedDocument`, and are written back by the PDF writer; device gray/RGB/CMYK paint sources also round-trip through PDF writeback for solid paints, gradient stops, mesh vertices and annotation colors; solid path, text, gradient-stop and mesh-vertex paints additionally retain ICCBased profiles and Separation/DeviceN colour spaces with sampled tint transforms through PDF writeback; annotation `/C` arrays still normalize to sRGB; pass-through JPEG images retain ICCBased, Separation, DeviceN and CMYK source color spaces, and Adobe APP14 CMYK JPEGs are written with an inverting Decode array; unmasked JBIG2 images pass their page data through with `/JBIG2Decode` (external `/JBIG2Globals` are not retained); decoded images retain device, ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB colour spaces through raw sample writeback even when masked; effect-bearing images and 16-bit grayscale JPEGs still normalize to sRGB.
- PDF optional content: visible and hidden group membership round-trips through `Element::OptionalContent` with a visibility flag; renderers and text extraction skip hidden elements. Without supplied metadata the PDF writer infers group defaults from visible and hidden content (hidden-only groups default off) and still uses `/AllOff` membership dictionaries where a group is shared with visible content; `FixedDocument` optional-content group metadata and alternate configurations are written as default `/ON`/`/OFF`, `/D /Locked`, `/RBGroups`, `/ListMode` and `/Configs` entries including per-configuration `/Locked`, `/RBGroups` and `/ListMode`, while OCG `/Intent` arrays and `/Usage` entries (including creator info, Zoom, language, export, print, view, user and page-element) round-trip; creator-info scalar, array, dictionary and null values round-trip (nested structures are depth-limited), and callers building a `FixedDocument` from a PDF can copy OCG metadata with `DocumentSource::import_optional_content_metadata` or load the complete document with `DocumentSource::load_fixed_document` / `Document::load_fixed_document` (also available as inherent `load_fixed_document` methods on the PDF readers). OFD and other formats without optional content write visible children and skip hidden ones.
- PDF transparency groups: the writer round-trips non-normal blend modes, isolation, knockout and soft masks as Form XObjects and preserves group opacity through the nonstroking alpha constant on transparency-group forms.
- The page cache accounts for page structure only; fonts and images are shared document resources.
- The GPU backend covers solid fills, solid and gradient strokes for paths and text, linear and radial gradients for paths and text fills, nested clipping, blend modes, group opacity, soft masks, tiling patterns, knockout groups, drop shadows, atlas-backed text and RGBA images. Path strokes honor caps, joins, miter limits, dashes and dash offsets, and curves/arcs are flattened at zoom-aware tolerance. Known full-scene limitations: non-isolated transparency groups inherit the backdrop in tiny-skia and GPU, including knockout groups; CPU handles clip-only groups and layered groups through backdrop snapshots, including nested non-isolated groups opened inside tiling or shadow sub-renders and excluding layers opened outside those sub-renders; `WgpuCapabilities::supports_isolated_groups()` returns `true`. Gaussian shadow blur is tile-local at region boundaries unless captures reserve a margin with `create_capture_with_margin`. Group drop shadows use one shared silhouette across their children. GPU decoding, image commands without a drawable size and unknown future paint/blend variants are reported through `WgpuBackend::diagnostics()` / `take_diagnostics()`; `shadow_margin_px()` computes the capture margin a scene's shadows need; `WgpuCapabilities` exposes additive helper methods for soft masks, knockout groups, tiling, shadows and isolation.
- The wgpu backend exposes reusable `WgpuCapture` targets and `WgpuReadback` buffers for tile loops: one submission encodes rendering plus readback, callers can poll with `try_wait()` or block with `wait()`, `shadow_margin_px()` computes the required shadow context, and `create_capture_with_margin` reserves it around each logical tile before cropping the result back. Targets, readbacks and captures are limited to 4096 pixels per side and 16,777,216 pixels with explicit errors (a hard cap below some device limits); oversized pages render as tiles. The shared path-layer pool is also capped at 64 MiB, and GPU tests skip when no adapter is available.
- OFD group opacity is written as OFD `CompositeObject`/`CompositeGraphicUnit` resources, while
  OFD pattern and mesh fills are preserved by the reader and written natively by the OFD writer;
  `OfdWriteOptions` can opt into `UnsupportedGroupPolicy::Rasterize { dpi }`, which rasterizes
  pages with blend modes, soft masks, isolation or knockout through the CPU renderer (pages with
  annotations stay approximated so metadata survives);
  PDF tiling patterns are read into `TilingElement` and clipped fills are written back as native
  PatternType 1 patterns, clipped `NativeFill::Pattern` fills (including reflected cells and
  page-relative patterns with or without a recorded origin offset)
  also convert natively, and `NativeFill::Mesh` fills (including explicit triangle lists) are
  written as native Type 4 shadings, with varying vertex alpha encoded by a DeviceGray soft mask.
  Direct PDF mesh shadings retain up to 1,048,576 triangles (the shading extraction cap) as
  `NativeFill::Mesh` with sampled rendering children for native writeback; direct Type 1 `/sh`
  function shadings and type-1/mesh shading patterns also get native meshes, while meshes
  above the cap remain sampled, and unclipped tiling groups use their paint bounds or scene size.
- DOCX is laid out eagerly when opened, so its page count and layout cost are paid up front; the page cache then caches laid-out pages instead of deferring parsing. `Document::open_docx_with_page_callback` exposes finalized pages as layout proceeds for simple single-pass documents, enabling first-page rendering before the rest completes; multi-pass documents (TOC, total-page fields or floats) first stabilize their page metadata and then stream pages during a final pagination pass. PPTX is composed and typeset eagerly for the same reason.
- PPTX writing maps each Fixed IR page to one slide: paths become DrawingML custom geometry, text becomes editable text boxes, images are embedded as media with their colour-effect lists and masks baked into alpha PNGs, and page links become transparent hyperlink shapes for external URIs and internal slide jumps. Group clips, masks, blend modes, isolation, knockout, shadows, annotations, anchors, the outline and attachments are flattened or omitted and reported as downgrade diagnostics; fills and strokes are written as sRGB, with linear/radial gradients approximated, and each page uses the first page's dimensions (pages with other sizes are reported). `PptxWriteOptions::unsupported_group_policy = Rasterize { dpi }` instead embeds a CPU-rendered full-page image for pages with unsupported group state, except pages with annotations.
- PPTX reading approximates PowerPoint: preset geometries are evaluated from the compact outlines or the ECMA-376 DrawingML definition table, and only names absent from both fall back to their bounding box; table styles other than the built-in Medium Style 2 - Accent 1 fall back to a plain grid; charts cover column/bar, line, scatter, bubble, radar, area, stock, surface and pie (3-D variants are drawn flat, doughnut is drawn as pie, stock charts draw series lines with high-low ranges, surface charts draw a colour grid, pie-of-pie charts draw two side pies, and smooth curves and dashed or dotted lines are drawn straight or solid); SmartArt diagrams use their stored drawings; OLE objects use their preview pictures; WMF/EMF pictures are replayed with native EMF+ support and a pure-Rust legacy GDI fallback, and each picture reports EMF+ gaps and fallback record counts as diagnostics (compressed bitmaps and embedded EMF metafile images drawn with EMF+ `DrawImage` / `DrawImagePoints` (bitmap source rectangles crop to their destination quad), EMF+ clip paths and rectangles in Replace, Intersect, Union, XOR, Exclude and Complement modes (union/XOR/complement are emitted as one clipped draw per disjunctive term, so overlapping terms may redraw translucent paint; `OffsetClip`, page scale/units and translate/scale/rotate world transforms are applied), EMF+ region fills from rectangle, path and boolean region node trees (boolean regions are rendered as clipped terms, so overlapping terms can redraw translucent paint), pie and arc fills/strokes, closed and open cardinal curves and Beziers (including relative point arrays), hatch brushes on rectangle, polygon, ellipse and path fills for all 53 EMF+ hatch styles, bitmap texture brushes tiled in Tile/TileFlipX/TileFlipY/TileFlipXY modes for streams without a GetDC fallback and without brush transform or device-space flags, and `DrawString` text boxes with wrapping/NoWrap, layout clipping and alignment are now native; EMF+ pen caps, joins, miter limits, dash styles, dash offsets and custom dash arrays are applied; legacy GDI `ExtTextOutW` records use their Dx character-advance arrays when present and honour `ETO_OPAQUE` background rectangles and `ETO_CLIPPED` text bounds, and `EMR_SMALLTEXTOUT` supports UTF-16 or 8-bit small-character strings with optional bounds and `EMR_POLYTEXTOUTA/W` arrays of EmrText are emitted through the same text handling, and legacy `IntersectClipRect`, `ExcludeClipRect` and `OffsetClipRgn` maintain the DC clip state across save/restore, while `SelectClipPath` supports AND/DIFF/COPY and XOR when no clip is active (OR with no clip is a no-op; union/XOR over an existing clip is reported as skipped), and legacy `ExtSelectClipRgn` supports rectangle-region COPY/AND/DIFF plus OR/XOR when no clip is active; transformed or Clamp texture brushes, string trimming, tracking, margins, RTL/vertical writing and advanced string formats, and complex hatch patterns are still approximated); inner shadows, glows, reflections and soft edges are approximated with composed layers (filled-shape glows use a zero-offset blurred group shadow, reflections use four clipped fade bands, and inner shadows add four clipped inner-edge stroke layers for their blur radius); known preset pattern fills are drawn as clipped tiled vector geometry (with simplified density/confetti motifs and a blended-solid fallback for unknown presets or oversized fills), text reflections are approximated by four mirrored fade bands below the text, and text inner shadows/soft edges are still not drawn; and audio/video, animations, transitions, notes and comments are ignored. Scheme colours — with PowerPoint's own transform arithmetic: tint and shade blend towards white or black in linear light and the luminance and saturation transforms work in HSL — and fonts resolve through the theme; layout and master placeholder placement and the `p:txStyles` cascade are applied, including the theme background fills (`p:bgRef`, whose path gradients follow PowerPoint's squared-distance ramp) and picture backgrounds, and the text cascade carries the placeholder `a:lstStyle` overrides from the layout and master and from the shape itself level by level and field by field. Run tracking (`a:rPr@spc`) is laid out; bullet markers keep their own font, colour and size; picture colour effects (`a:duotone`, `a:lum`, `a:grayscl`, `a:biLevel`) are drawn; and `a:outerShdw` shadows are drawn by the CPU, tiny-skia and wgpu renderers through their group-shadow paths. Real decks are compared against PowerPoint page by page with `scripts/pptx-compare.ps1`.
- DOCX layout approximates Word (no line-by-line fidelity); table and header/footer fidelity is still being hardened. DOCX writeback restores semantic list numbering including marker run formatting, per-instance `w:lvlOverride` structure, picture-bullet definitions with their image relationships, section modes plus page-number format/start, vertical alignment and line numbering, table style definitions with conditional shading/paragraph formats, and named paragraph/character styles with style IDs, but each numId still receives its own abstract definition, the layout stage still renders picture-bullet markers as a text fallback, original absent-vs-explicit style overrides and conditional table-style border/run properties remain flattened, and section text direction, bidi, right-to-left gutters and document-grid properties are not represented.

- LaTeX is a restricted document adapter, not a TeX engine: it does not load packages, execute TeX programming constructs, resolve citations/BibTeX, or lay out nested floats. Only `\newcommand`/`\renewcommand` macros with required arguments (and an optional default) are expanded; unsupported commands and environments are reported through Flow IR diagnostics. It recognizes common standard document classes plus selected aliases, `geometry` margin/paper options, 10/11/12pt, landscape and one/two-column options, and converts beamer frames to slides; custom classes and full package semantics, beamer themes/overlays and page references are not modeled. `multicols`/`multicols*` regions are supported as whole-block local columns, with balanced or filled final pages and the `geometry` `columnsep` gap; `\columnbreak` is ignored, child blocks are never split across columns, and regions inside page-level columns, table cells or other frames, with unsupported content, or holding a block taller than a column fall back to one column with a Geometry diagnostic. The DOCX writer emits local regions as continuous sections; the DOCX reader exposes them as sections instead of reconstructing a local `Block::Columns`. Article and report receive the default centered page-number footer; a `\pagestyle{plain|empty}` before body content selects or suppresses it. `fancyhdr` styles support left/center/right header and footer slots, `\thepage`, header/footer rules, `E`/`O` page-parity qualifiers, `H`/`F` area filtering and named `\fancypagestyle` definitions; marks from `\markboth`/`\markright`/`\markleft` feed `\leftmark`/`\rightmark` through a multi-pass layout. Even/odd and first-page header/footer sets are populated from those qualifiers, and `\pagestyle`/`\thispagestyle` switches before body content can set the global or first-page style; switches after body content begins, independent named fancy styles, mark carry-over onto pages with no new marks and field-specific character styling are approximated or unsupported; book heading pages remain unmodeled. `\input`/`\include` recursively read files relative to the including file, with depth and total-size limits; filenames are not macro-expanded, `\includeonly` is not evaluated and `\include` does not force page breaks. Sections, captions and equations are numbered; sectioning commands invoked through TeX's `\begin` control-sequence resolution (for example `\begin{section}{Title}`) are treated as headings; `\label`/`\ref`/`\eqref` resolve even forward references, but labels inside multi-row alignments attach to the last numbered row. Local raster images support `width`, `height`, `scale`, `keepaspectratio`, `\graphicspath`, extension probing, 90-degree `angle`, and `trim`/`viewport` cropping; local PDF images are rasterized page by page with `page=N`. EPS/SVG images, arbitrary rotation angles, and full graphicx clipping semantics remain unsupported, and failed images leave an `[image unavailable: ...]` placeholder. Figure/table placement options are ignored and floats are laid out in reading order, except `wrapfigure`/`wraptable`, which are anchored as square-wrapping floats to the following paragraph. Side-by-side `minipage` environments are grouped into horizontal rows when they fit; standalone or tall minipages fall back to sequential flow, and tall rows cannot split across pages. Subfigures and `\captionof` are recognized, and subfigures with explicit widths are grouped into horizontal rows with an approximate inter-cell gap rather than stacked vertically. Plain `tabular`/`longtable` use content-driven natural widths, with fixed `p`/`m`/`b` columns preserved and spanning cells widening flexible columns; `tabular*`/`tabularx` use their declared widths. In auto-width tables, natural-width single-column `\multicolumn` and `\multirow` `*`-width cells turn their fixed-width column into a content-sized column; promoted columns still participate in table width fitting, and mixed fixed and natural cells in one column are approximated. Local table and paragraph setup such as `\def\arraystretch`, `\tabcolsep` and `\leftskip` is consumed but not applied. Preamble `\setcounter{secnumdepth}` controls which heading levels display numbers, and heading arguments may continue across lines. Hyperref `colorlinks` colors external `\url`/`\href` text, and `\hypersetup` `pdfinfo` or common `pdf...` metadata keys populate title, author, subject, keywords, creator and dates; link borders, bookmarks, `pdfusetitle`, producer metadata and internal or citation link colors are not modeled. Captions are upright and class-scaled. `\multirow` cells vertically center across the rows they span when the merge fits on one page. Nested tables, partial `\cline` rules, full `tabularx` width distribution details and complete vertical-rule placement are approximated. The `calendar` environment from `calendar.sty` is mapped to a seven-column table using `\StartingDayNumber`, `\day`, `\BlankDay`, `\daysep` and `\finishCalendar`; `\daysep` is approximated as an em dash, and the package's exact tabularx double rules and date-header minipages are not reproduced. Text font families are mapped from common font packages and fontspec family commands, with Latin fallback families for missing glyphs. Title and heading sizes and baseline spacing follow the class defaults. Common `titlesec` package options for heading alignment, family, weight and italic shape are applied; `sectsty` per-level `\sectionfont`-style declarations and the style code of `\titleformat`/`\titleformat*` are applied, while labels, separators, uppercase transforms, `\titlespacing`, titlesec size/spacing package options, and small-caps fonts beyond the approximation below are not modeled. Standard `article`/`report`/`book` documents also use LaTeX paragraph indentation and skip defaults; a preamble `\setlength` overrides `\parindent`/`\parskip`, and `\noindent` suppresses the indent without dropping its line's content. Standard inline font-size switches (`\tiny` through `\Huge`) and family/series/shape declarations (`\rm`, `\sf`, `\tt`, `\bf`, `\md`, `\it`, `\sl`, `\up`, `\em`, `\normalfont`) apply within the enclosing brace group or paragraph; `\fontsize`/`\selectfont` sets the run size, `\usefont` maps common family/series/shape codes approximately, and small caps are approximated by uppercasing lowercase letters at 80% of the current size. Declarations are not carried across paragraphs of an environment; inline size switches and `\fontsize` do not recompute the paragraph baselineskip. Color support covers `\textcolor`, `\color`, preamble `\definecolor`, common base color names plus a few common SVG/dvips names, two- and three-part `!` mixes and `RGB`/`rgb`/`HTML`/`gray`/`cmyk` models; `\colorlet`, arbitrary package color-name sets, other models and colors on fields are not modeled. Table `\rowcolor` and leading `\cellcolor` commands apply cell shading; `tcolorbox`, `mdframed` and `framed` environments are mapped to square bordered blocks with common background, title and border options. Inline box commands (`\makebox`, `\framebox`, `\raisebox`, `\parbox`, `\fbox`, `\colorbox` and `\fcolorbox`) preserve their text but ignore widths, raised baselines, frames and background colors; page background colors, rounded corners, gradients, shadows and advanced `tcolorbox`/`mdframed` options are not modeled. The stretch/shrink component of `\parskip` is ignored. `\today` expands to the current English date on native targets (UTC), while localized date formats are not modeled. Math uses the bundled KaTeX font set, so characters outside those faces (including CJK fallback glyphs) are skipped. The math source is retained, but DOCX writes it as `$...$`/`$$...$$` text with a diagnostic instead of native OMML; Markdown writes the source form. Optional spacing after `\\` is accepted but ignored, and trailing text after a non-math environment's `\end` on the same line is not recovered. Tabbing commands such as `\=` and `\>`, and the `\t` tie accent, are not supported. Text styles declare Latin fallback families (`Times New Roman`, `Arial`, `DejaVu Sans` and `DejaVu Serif`) so glyphs missing from the primary font can resolve through available fallbacks; if no available font covers a character, layout reports a missing-glyph warning. PDF, OFD and PPTX receive the vector paths produced through layout.

Prioritized EMF/EMF+ correctness work is tracked in [docs/emf-fidelity-plan.md](docs/emf-fidelity-plan.md).

## Status & Roadmap

| Phase | Content | State |
|---|---|---|
| R1 Reader kernel | IR, OFD reading, CPU rendering, text layer, page cache | done |
| R2 Flow documents | Flow IR, layout (columns/tables/headers/footers/TOC), DOCX read/write, creation API | in progress |
| R2.5 Presentations | Composed IR, Composed → Fixed typesetting, PPTX read (package, layout/master/theme, shapes, pictures, text) | in progress |
| R3 PDF hardening | fonts/CMaps, patterns, transparency, encryption, malformed files | in progress |
| R4 Document capabilities | annotations/forms, attachments, outline editing, GPU | planned |

## Verification

```bash
cargo test --workspace
```

Acceptance highlights: generated OFD is strictly readable and byte-identical after a strict rewrite; layout digests are stable across platforms; reader memory stays bounded as page count grows; selection/search never re-parse pages; a damaged page does not affect others.

## Docs & License

- [Architecture](docs/architecture.md) · [Render IR](docs/render-ir.md) · [Development plan](docs/development-plan.md) · [Format/IR capability matrix](docs/format-ir-capability-matrix.md) · [Facade & Reader](crates/ofdbox-folio/README.md) · [IR](crates/ofdbox-folio-ir/README.md) · [Layout](crates/ofdbox-folio-layout/README.md) · [OFD](crates/ofdbox-folio-ofd/README.md) · [PDF](crates/ofdbox-folio-pdf/README.md) · [DOCX](crates/ofdbox-folio-docx/README.md) · [Render](crates/ofdbox-folio-render/README.md)
- 中文文档：[架构](docs/architecture.zh-CN.md) · [门面 & Reader](crates/ofdbox-folio/README.zh-CN.md) · [IR](crates/ofdbox-folio-ir/README.zh-CN.md) · [排版](crates/ofdbox-folio-layout/README.zh-CN.md) · [OFD](crates/ofdbox-folio-ofd/README.zh-CN.md) · [PDF](crates/ofdbox-folio-pdf/README.zh-CN.md) · [DOCX](crates/ofdbox-folio-docx/README.zh-CN.md) · [渲染](crates/ofdbox-folio-render/README.zh-CN.md)
- [中文 README](README.zh-CN.md)

Dual-licensed under MIT or Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT) · [LICENSE-APACHE](LICENSE-APACHE). Math dependencies and the bundled KaTeX fonts are covered by [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
