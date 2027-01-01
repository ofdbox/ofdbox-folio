# Changelog

All notable changes to this workspace are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Restricted LaTeX reader**: `ofdbox-folio-latex` reads an article-like
  LaTeX subset into Flow IR — title/author/date and `\maketitle`, headings,
  paragraphs and inline formatting, itemize/enumerate lists, quotes, verbatim,
  simple `tabular`, images with size options, captions, footnotes, URLs,
  `\tableofcontents`, page breaks, simple `\newcommand`/`\renewcommand` macros,
  and inline/display math environments. Unsupported commands and environments
  are reported through diagnostics instead of failing the document.
- **LaTeX hyperref colors and PDF metadata**: `\hypersetup` and `hyperref`
  package options now apply `colorlinks`/`urlcolor` colors to external `\url`
  and `\href` text, using hyperref's default URL color when no color is given,
  and `pdfinfo` plus common `pdftitle`/`pdfauthor`/`pdfsubject`/`pdfkeywords`/
  `pdfcreator` keys populate Flow IR document metadata. Link borders, bookmarks,
  `pdfusetitle`, producer metadata and internal or citation link colors remain
  unmodeled.
- **LaTeX image handling**: `ofdbox-folio-latex` now resolves `\graphicspath`
  and extensionless image names, supports `width`/`height` lengths relative to
  page text dimensions and `scale`/`keepaspectratio`, centers images from
  `figure`/`table` environments after stripping placement options, and numbers
  captions with document-local `Figure N:`/`Table N:` prefixes. Missing or
  unsupported image files are reported through diagnostics.
- **LaTeX PDF images and raster transforms**: local PDF images are rasterized
  page by page through the existing PDF/CPU renderer, with `page=N` selection
  and a KaTeX Main fallback for embedded Type 1 fonts. Raster images support
  counter-clockwise 90-degree `angle` multiples plus `trim`/`viewport` cropping;
  `clip` is accepted. Facade path opening now resolves relative LaTeX images
  against the `.tex` directory, and failed images leave an
  `[image unavailable: ...]` placeholder. The `pdf-images` and `image-options`
  features are enabled by default; EPS/SVG images, arbitrary rotation angles
  and full graphicx clipping semantics remain unsupported.
- **LaTeX layout and numbering**: `ofdbox-folio-latex` applies standard
  article/report/book/letter/beamer class presets with 10/11/12pt, paper,
  landscape and one/two-column options, parses common `geometry` package
  margins and text dimensions, and turns beamer frames into page breaks with
  slide titles. Sections, figure/table captions and equation/align rows are
  numbered; `\label`, `\ref` and `\eqref` resolve forward references, and
  table-of-contents entries carry section numbers. The layout engine no longer
  executes page breaks while measuring keep-with-next chains, preventing blank
  pages before slide frames. Custom classes, beamer themes/overlays, page
  references and full package semantics remain out of scope.
- **LaTeX tables**: `ofdbox-folio-latex` now handles `tabular`, `tabular*`,
  `tabularx` and `longtable` environments with `l`/`c`/`r`/`X` and `p`/`m`/`b`
  column specifications, fixed column widths, horizontal rules
  (`\hline`/`\toprule`/`\midrule`/`\bottomrule`), header-row detection and
  `\multicolumn`/`\multirow` spans, including vertical-rule hints from the
  column specification. Nested tables, partial `\cline` rules and full
  `tabularx`/vertical-rule semantics remain approximated.
- **LaTeX nested lists**: nested `itemize`, `enumerate` and `description`
  environments now render with per-depth indentation and markers. Optional
  `\item[...]` labels, enumitem-style `label`/`start`/`resume` options,
  legacy enumerate labels such as `[(a)]`/`[i]`, and preamble `\setlist`
  defaults are supported; list counters resume per depth. Other enumitem
  options are ignored and label formatting is flattened.
- **LaTeX file includes**: `\input` (braced or unbraced) and `\include` now
  recursively read `.tex` files relative to the including file, including
  preamble macro definitions and body content. Includes are cycle-checked and
  bounded to 16 nested levels and 4,000,000 included characters; missing,
  recursive, oversized or non-UTF-8 files produce diagnostics and are skipped.
  Relative images inside included files are resolved against the included
  file's directory. Filenames are not macro-expanded, `\includeonly` is not
  evaluated and `\include` does not add page breaks.
- **LaTeX text fonts**: map common text font packages (`times`/`mathptmx`,
  `mathpazo`, `lmodern`, `fourier`, `libertine`, `ebgaramond`, `charter`,
  `bookman`, `helvet`, `courier` and others) and fontspec
  `\setmainfont`/`\setsansfont`/`\setmonofont` plus CJK family commands to
  Flow IR font families; `\textsf` uses the mapped sans family. Heading sizes
  now follow article/report size tables for 10/11/12pt and scale the chapter
  level for report/book classes.
- **LaTeX subfigures and standalone captions**: recognize `subfigure`
  environments (including their width argument for `\linewidth`-relative
  content), `\subcaption`/`\caption` inside subfigures, subfigure labels as
  parent number plus letter, and `\captionof{figure|table}` (including inside
  `center`/`flushleft`/`flushright` blocks); `figure*`/`table*` use the same
  caption flow. Subfigures with explicit widths are grouped into a new
  `Block::Row` horizontal group, so they lay out side by side instead of
  stacking vertically. The inter-cell gap is approximate; `\hfill` and other
  horizontal glue are not measured precisely, and float placement options
  remain reading-order approximations.
- **Flow IR horizontal rows**: add `Block::Row`, `RowBlock` and `RowCell` for
  fixed-width cells that share a row. Layout lowers a row to a borderless
  single-row table, DOCX writes that table, and Markdown flattens the cells in
  order. The row is reusable for other horizontal block groups beyond LaTeX
  subfigures.
- **LaTeX multicols and local column regions**: add `Block::Columns` for
  mid-page column regions. `multicols`/`multicols*` map to it with their
  column count, the `geometry` `columnsep` gap, and a final page balanced for
  `multicols` or filled left to right for `multicols*`; a leading `multicols`
  group inside an `enumerate` keeps the outer list numbering. Layout flows
  whole child blocks through equal-width columns and resumes surrounding
  content below the region. Unsupported, nested or over-tall cases fall back
  to one-column flow with a diagnostic, and `\columnbreak` is ignored. DOCX
  writes local regions as continuous sections with matching `w:cols`, while
  Markdown flattens them in source order.
- **LaTeX typography defaults**: body paragraphs now use the class baseline skip
  (12pt/13.6pt/14.5pt for 10/11/12pt) instead of a fixed 1.25× font-metric
  multiple. Article/report/book title blocks use upright class-scaled `\LARGE`
  titles with `\large` author/date text, and `\today` expands to the current
  English date on native targets. Adds parser and unit coverage for baseline
  spacing, title styles and date conversion.
- **LaTeX paragraph indentation and spacing**: standard article/report/book
  classes now use their paragraph indent defaults (15pt/17pt/1.5em for
  10/11/12pt, or 1em in two-column mode) and zero default paragraph skip.
  Preamble `\setlength` commands can override `\parindent` and `\parskip` (the
  base dimension of a value with `plus`/`minus` components is used), and
  `\noindent` suppresses the paragraph indent while preserving the rest of its
  line, including a following environment. The `palatino` package maps to
  Palatino Linotype. Adds parser coverage for default indents, heading and
  noindent suppression, preamble overrides and package mapping.
- **LaTeX titlesec package options**: common `titlesec` options now control
  heading alignment (`center`, `raggedright`, `raggedleft`), family (`rm`,
  `sf`, `tt`), weight (`bf`, `md`) and italic shape (`up`, `it`, `sl`), with
  later options taking precedence. Adds parser coverage for centered sans bold
  headings and option ordering.
- **LaTeX heading declarations and section environments**: support standard
  inline font-size switches (`\tiny` through `\Huge`) and family/series/shape
  declarations (`\rm`, `\sf`, `\tt`, `\bf`, `\md`, `\it`, `\sl`, `\up`, `\em`,
  `\normalfont`) with brace-group/paragraph scoping. Sectioning commands used
  through TeX's `\begin` resolution (for example `\begin{section}{Title}`) are
  now recognized as numbered headings, matching TeX's behavior for that input.
  Declarations that span multiple paragraphs of an environment remain
  unsupported, and inline size switches do not recompute the paragraph
  baselineskip. Adds parser coverage
  for the section environment, a `\Large` centered title, group-scoped `\bf`
  and the class font-size tables.
- **LaTeX color commands and definitions**: support `\textcolor`, `\color`
  declarations and preamble `\definecolor` definitions with `RGB`, `rgb`,
  `HTML`, `gray` and `cmyk` models, common base color names and two- or
  three-part `!` mixes. Color state follows brace groups and paragraphs, so
  colored text in headers, footers and body content no longer leaks the color
  name as text. Adds parser coverage for color declarations, custom colors,
  models, mixes and fancy footer content. `\colorlet`, arbitrary package
  color-name sets, unsupported color models and colors on fields remain outside
  the model.
- **LaTeX heading and text style declarations**: apply `sectsty`
  per-heading `\sectionfont`-style codes and the style portion of
  `\titleformat`/`\titleformat*`, including color, family, size, weight, shape
  and alignment declarations. Add `\fontsize`/`\selectfont` and `\usefont`
  inline switches, and approximate small caps with uppercased lowercase
  letters at 80% size. Heading labels, separators, uppercase transforms,
  `\titlespacing` spacing and titlesec package size/spacing options remain
  unmodeled. Adds parser coverage for per-level heading styles, titleformat
  style code, font size/family switching, small caps scoping and chapter-class
  level mapping.
- **LaTeX page-style parity and first-page overrides**: parse `fancyhdr`
  `E`/`O` parity qualifiers and `H`/`F` area filters into separate odd/even
  header and footer sets, populate `HeaderFooterSet.even` and
  `PageSetup.even_and_odd_headers`, and honor `\pagestyle`/`\thispagestyle`
  before body content (including directly after `\maketitle`) to set global
  and first-page styles. Later style switches remain unsupported; independent
  named fancy styles remain approximated. Adds parser coverage for even/odd
  sets, area filters and first-page headers/footers.
- **LaTeX minipage rows and wrapped floats**: group adjacent `minipage`
  environments into horizontal rows with `t`/`c`/`b` vertical alignment when
  they fit, while standalone or tall minipages fall back to sequential flow so
  content remains breakable; approximate `wrapfigure`/`wraptable` as
  square-wrapping floats anchored to the following paragraph. Adds parser
  coverage for side-by-side rows, standalone/tall fallback and wrapped float
  placement.
- **LaTeX table backgrounds and block boxes**: apply leading `\rowcolor` and
  `\cellcolor` commands as cell shading, recognize a few common SVG/dvips color
  names alongside the base palette, and render `tcolorbox`, `mdframed` and
  `framed` environments as square bordered blocks with common background,
  title and border options. Inline `\colorbox`/`\fcolorbox`/`\fbox`, page
  background colors, rounded corners, gradients, shadows and advanced
  tcolorbox/mdframed options remain unmodeled. Adds parser coverage for table
  row/cell backgrounds and block boxes, including boxes inside list items.
- **LaTeX table sizing and captions**: plain `tabular`/`longtable` now use
  content-driven natural widths (`Table::autofit`) while `tabular*`/`tabularx`
  keep their declared widths. Autofit preserves fixed column widths and widens
  flexible columns to fit spanning cells. Captions use upright, class-scaled
  text instead of fixed 9pt italic.
- **LaTeX multirow alignment**: `\multirow` start cells now vertically center
  across the rows they span when the merged region fits on one page. Layout uses
  the combined measured height of the spanned rows and supports Center/Bottom
  alignment for vertical merges; merges split by a page break keep top
  alignment. Adds parser and layout regression coverage.
- **LaTeX fullpage margins**: the `fullpage` package now applies its uniform
  margins (1in by default, 1.5cm with the `cm` option) and supported page-style
  options, respecting source order relative to `geometry`.
- **LaTeX page-number footers**: article and report documents now get the
  standard centered page-number footer. A preamble `\pagestyle{plain}` enables
  it and `\pagestyle{empty}` suppresses it; other page styles are reported as
  unsupported unless provided by the `fancyhdr` subset below. Book heading pages
  and per-page `\thispagestyle` remain outside the current model.
- **LaTeX fancyhdr headers, footers and marks**: support `fancyhdr` header and
  footer slots (`\fancyhead`/`\fancyfoot`, `\lhead`/`\chead`/`\rhead`/
  `\lfoot`/`\cfoot`/`\rfoot`, `\fancyhf`), `\thepage`, `\headrulewidth`/
  `\footrulewidth`, `\pagestyle{fancy|fancyplain}` and named
  `\fancypagestyle` definitions. Header and footer content is macro-expanded
  and parsed through the inline parser. Page marks from `\markboth`/`\markright`/
  `\markleft` feed `\leftmark`/`\rightmark` through a multi-pass layout, and the
  `\fancyplain{plain}{fancy}` wrapper selects its fancy branch. Even/odd
  position qualifiers, first/even page style sets, per-page `\thispagestyle`,
  independent custom fancy styles, mark carry-over onto pages with no new marks
  and field-specific character styling are approximated or unsupported. Adds
  parser and layout coverage.
- **Math layout with RaTeX**: `Inline::Math` carries `MathRun` source, display
  mode and style through Flow IR. The new `ofdbox-folio-math` crate parses and
  lays out formulas with RaTeX 0.1.16 and the bundled KaTeX fonts, returning
  vector paths plus width, height and depth; layout uses those metrics for
  baseline alignment and line height. Invalid formulas fall back to `$...$`
  source text with a diagnostic.
- **Facade support**: `Document::from_latex`, the `SourceFormat::Latex` hint,
  `.tex`/`.latex` path detection, the `latex` and `math` features (both in the
  default set), and Markdown output that preserves `$...$`/`$$...$$` source.
  DOCX writes formula source as text with a diagnostic because native OMML is
  not implemented.
- **LaTeX calendar tables**: recognize the common `calendar.sty` `calendar`
  environment and map `\StartingDayNumber`, `\day`, `\BlankDay`, `\daysep` and
  `\finishCalendar` to a seven-column Flow IR table with weekday headers,
  per-day dates and scriptsize activities. `\daysep` is rendered as an em dash;
  the package's double header rules and date-header minipages are approximated.
- **LaTeX text symbol coverage**: map common text symbols and logos such as
  `\LaTeX`, `\TeX`, `\textbackslash`, ellipses, bullets, quotes, currency
  marks and punctuation symbols instead of reporting them as unsupported.
- **LaTeX inline box text**: recognize `\makebox`, `\framebox`, `\raisebox`,
  `\parbox`, `\fbox`, `\colorbox` and `\fcolorbox`, consume their dimension,
  optional and color arguments, and preserve the boxed text. Box widths,
  raised baselines, frames and background colors are not applied.
- **LaTeX diacritics and special letters**: compose common accent commands
  (acute, grave, circumflex, diaeresis, tilde, cedilla, caron, breve, double
  acute, ring, ogonek, dot, dot below and macron below) into precomposed
  Unicode, and map `\i`, `\j`, `\o`, `\aa`, `\ae`, `\oe`, `\ss` and `\l` text
  letters. Adds parser coverage for accented words, formatted accents and
  special letters.
- **LaTeX text font fallbacks**: declare Latin fallback families (`Times New
  Roman`, `Arial`, `DejaVu Sans` and `DejaVu Serif`) on text and code styles so
  glyphs missing from the primary font resolve through available fallbacks.
  This clears missing-glyph layout warnings for accented and extended-Latin
  samples while keeping page counts unchanged.

### Changed

- **CI package gate**: the package job now checks that every workspace package
  at the current version exists on crates.io before running
  `cargo package --workspace`, so a new crate that has not been released yet
  does not fail the gate. The Release workflow publishes the new math and LaTeX
  crates before the crates that depend on them.

### Fixed

- **LaTeX heading numbering and multiline titles**: preamble
  `\setcounter{secnumdepth}{...}` now hides heading numbers for levels deeper
  than the requested depth, and heading commands whose title group continues on
  later lines are collected instead of falling back to unsupported text. Labels
  on suppressed and multiline headings continue to resolve.
- **LaTeX table cell widths and setup leakage**: natural-width single-column
  `\multicolumn` and `\multirow` `*`-width cells now promote their fixed-width
  column to a content-sized column in auto-width tables, fixing label columns
  that wrapped one character per line. Local table/paragraph setup lines such
  as `{\def\arraystretch{...}\tabcolsep=...}` and `\leftskip` assignments are
  consumed instead of being emitted as body text.
- **LaTeX environment paragraph boundaries**: blank lines inside captured
  environment bodies are preserved, so paragraph splits in `multicols` and
  blank lines in verbatim no longer collapse into one block. Body-level
  `\setlength`/`\addtolength` configurations no longer leak their arguments
  into list or paragraph text.
- **LaTeX zero-length overrides**: `\parindent`, `\parskip`, `\headrulewidth`
  and `\footrulewidth` values of `0pt` are now honored instead of being treated
  as missing lengths.
- **Table pagination inside frames**: tables in headers, footers and cells no
  longer start a new page flow when a row exceeds its frame; a tall header table
  used to recurse through header layout until the stack overflowed.
- **LaTeX metadata leakage**: bibliography-print commands
  (`\printbibliography`, `\bibliography`, `\bibliographystyle`,
  `\addbibresource`, `\nocite`) are now metadata no-ops instead of dumping
  their arguments into body text. Citations and bibliography entries remain
  unsupported.
- **LaTeX display math grouping**: `\[...\]` and `$$...$$` now become separate
  centered display-math blocks instead of inline runs inside the surrounding
  text, and `eqnarray`/`eqnarray*` rows map to `align`/`align*` instead of
  leaking TeX alignment tabs into body text.
- **LaTeX UTF-8 byte-order marks**: a leading U+FEFF in the main LaTeX source
  or an included file is now stripped before parsing, so BOM-prefixed files do
  not break environment detection or consume the first character of
  `\item` content.
- **LaTeX line-break, group and assignment parsing**: `\\[len]` and `\\*[len]`
  now consume their optional spacing instead of leaking it as text, paragraph
  splitting keeps brace groups open across comment-only lines, simple
  `\command=value` TeX register assignments are ignored instead of leaking
  their right-hand side, and an unsupported command no longer consumes the
  next token when it has no braced argument. Adds parser coverage for optional
  line-break spacing, comment-only group continuation, assignments and
  unsupported commands.
- **LaTeX embedded display math and line-break whitespace**: displayed-math
  environments that begin after paragraph text are now parsed as display math,
  trailing text after their `\end` is kept, and whitespace immediately after a
  `\\` line break no longer adds a leading space to the next line. Adds parser
  coverage for mid-paragraph math environments, preserved trailing text,
  common text symbols and line-break whitespace.

## [0.6.0] - 2026-12-28

### Fixed

- **PDF CMS detached signatures**: signed attributes are now checked against
  the byte-range digest through the `messageDigest` attribute; a valid
  signature over signed attributes with a mismatched or missing detached
  content digest no longer reports as valid. Attached CMS verification is
  unchanged.

### Added

- **DOCX/PPTX mutation smoke tests**: deterministic truncation, bit-flip and
  random-byte tests now cover in-memory generated DOCX and PPTX packages through
  the facade, complementing the OFD/PDF malformed fixtures.
- **PageLoader convenience APIs**: `PageLoader::open_path`,
  `open_path_with`, `open_bytes`, `page_count` and `prefetch_around` wrap the
  spawn/request workflow, with `PageLoaderOptions` for explicit format, cache
  budget and encrypted-document password. The worker still owns the `Document`
  and returns `Arc<Page>` values.
- **PPTX image-mask baking**: masked image elements are decoded with their masks
  applied and embedded as alpha PNGs instead of dropping the mask; colour-effect
  XML is still written on the picture. Failed mask composition keeps the
  unmasked image with a diagnostic. Pages with only image masks no longer
  trigger the rasterization fallback.
- **DOCX advanced section properties**: `PageSetup` now round-trips
  `w:pgNumType` page-number format/start, `w:vAlign` section vertical
  alignment and `w:lnNumType` line-numbering settings through the DOCX reader
  and writer. Text direction, bidi, right-to-left gutters and document-grid
  properties remain unmodelled.
- **PDF list-box, multi-select and comb appearances**: generated `/AP`
  appearance streams now draw choice list boxes with all visible options and
  selected-row highlights, multi-select selections, and `Comb` text fields as
  divided character cells. Combo boxes keep the selected text appearance.
  Non-WinAnsi values still fall back to `/NeedAppearances`.
- **DOCX picture bullets**: list levels now retain a picture-bullet image asset
  and the reader resolves `w:numPicBullet` relationships; the writer emits
  `<w:numPicBullet>` VML definitions, numbering part image relationships,
  `<w:lvlPicBulletId>` references and the media files. The layout stage still
  renders picture-bullet markers as a text fallback.
- **DOCX numbering level overrides**: numbering definitions now retain the base
  `abstractNum` levels separately from resolved per-instance levels and keep
  `w:lvlOverride` entries (`w:startOverride` and replacement `w:lvl`). The writer
  emits the base abstract levels plus the original override structure instead of
  flattening both into the resolved level list.
- **PDF ICC/spot shading colors**: gradient stops and mesh vertices whose
  `ColorSource::ColorSpace` entries share an ICCBased, Separation or DeviceN
  space now write that space into the shading dictionary instead of collapsing
  to sRGB. Mixed or device source colors keep the existing DeviceGray/RGB/CMYK
  selection. Annotation `/C` metadata arrays remain device colors.
- **PDF masked image pass-through**: pass-through JPEG, JPEG 2000, JBIG2, CCITT
  and raw-sample images now write their mask as a separate `/SMask` image
  instead of forcing the base image to decode to RGB. Raw images therefore keep
  device, ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB color
  spaces even when masked.
- **PDF JBIG2 pass-through**: unmasked JBIG2 image XObjects are written back
  with their original page data and `/Filter /JBIG2Decode`, `/ColorSpace
  /DeviceGray` (or the retained colour space) and `/BitsPerComponent 1` instead
  of being decoded to sRGB. External `/JBIG2Globals` are not retained.
- **Malformed-input smoke tests**: deterministic truncation, bit-flip, fill and
  swap mutations of OFD and PDF fixtures plus arbitrary bytes are opened through
  the facade, with bounded page/page-text reads, so parser panic regressions
  surface in regular CI runs.
- **Background page loader**: the native `threaded` feature now exposes
  `PageLoader` / `PageLoaderEvent`. A worker owns the `Document` and returns
  immutable `Arc<Page>` values for requests and prefetches; queued requests can
  be cancelled and damaged pages arrive as placeholders with their error.
  `PageLoader::spawn` opens the document inside the worker, so `Document` does
  not need to be `Send`.
- **PDF AcroForm appearance coverage**: generated text and choice field
  appearances now encode WinAnsi characters, wrap Multiline fields into
  multiple lines that shrink to fit, and mask Password fields with asterisks
  instead of falling back to `/NeedAppearances`. Unsupported characters still
  retain `/NeedAppearances` so the viewer can regenerate the appearance.
- **PDF CMYK JPEG pass-through**: Adobe APP14 CMYK/YCCK JPEGs are now
  embedded directly with `/Filter /DCTDecode`, `/ColorSpace /DeviceCMYK` and
  `/Decode [1 0 1 0 1 0 1 0]`, preserving the original JPEG bytes instead of
  decoding to RGB. Non-Adobe four-component JPEGs keep their direct byte stream
  without that Decode array.
- **PPTX rasterization fallback**: `PptxWriteOptions::unsupported_group_policy`
  now accepts `Rasterize { dpi }`. Pages containing clips, masks, blend modes,
  isolation, knockout, tiling/native fills, group shadows or image masks are
  rendered through the CPU renderer and embedded as one full-page PNG; pages
  with annotations stay on the approximation path. `PptxUnsupportedGroupPolicy`
  is exported from the crate.
- **PPTX image colour effects**: image `a:blip` effects now round-trip
  (`duotone`, `lum`, `grayscl`, `biLevel`). The writer emits them in order with
  the same threshold/brightness/contrast scaling the reader interprets, and
  image masks remain the documented raster-only residual.
- **PPTX writeback links**: `Page.links` are written as transparent DrawingML
  shapes carrying hyperlink actions. External URIs become external hyperlink
  relationships, internal page targets become slide-jump relationships, and each
  link shape uses the link rectangle. Anchor targets and out-of-range page
  targets remain unsupported and are counted in the downgrade report.
- **DOCX numbering marker formatting**: `ListLevel.style` carries marker run
  properties (font, size, bold/italic, colour and the other Flow text-style
  fields) from `w:lvl/w:rPr`. Readers merge those properties into the marker
  inserted into list paragraphs for layout, and the writer emits them as
  `w:lvl/w:rPr` in `numbering.xml`. Picture bullets and the original
  `w:lvlOverride` structure remain flattened.
- **DOCX table style definitions**: Flow IR now carries named table styles with
  borders, cell padding, alignment, width, table look flags, cell paragraph
  properties and conditional shading/paragraph formats. Readers export table
  style definitions and table look flags; the writer emits complete `w:style`
  table definitions with `w:tblPr`, `w:pPr`, `w:tblLook` and `w:tblStylePr`.
  Conditional border/run properties and other unmodelled table-style metadata
  remain flattened or omitted.
- **DOCX named-style round-trip**: DOCX readers export named paragraph and
  character style definitions (names, `based_on`, default-style IDs and resolved
  paragraph/run properties) into `FlowDocument.styles`, while paragraphs and runs
  retain their style IDs. The writer emits those definitions again, including
  `w:default="1"`, paragraph-style run properties and paragraph/run style
  references. Original absent-vs-explicit overrides and unmodelled style metadata
  such as `next`/`link`/hidden flags remain flattened or omitted.
- **DOCX semantic writeback**: Flow IR now carries native list numbering
  (`StyleSheet.numbering`, `Paragraph.numbering`), section start, title-page and
  even/odd header flags, and table style IDs. The DOCX writer emits
  `numbering.xml` with levels and restart rules, strips the marker prefixes
  readers insert for layout, writes section `w:type`, `w:titlePg`, and
  `settings.xml` (even/odd headers and TOC field update), and writes
  `w:tblStyle` plus a style entry in `styles.xml`. Readers round-trip these
  fields. Original named paragraph/character style chains, conditional table
  style definitions, picture bullets and numbering-level marker run formatting
  remain flattened or omitted.
- **PDF-to-FixedDocument import**: `DocumentSource::load_fixed_document`,
  `Document::load_fixed_document` and the hayro/lopdf readers' inherent
  `load_fixed_document` methods load every page and copy metadata, outline,
  attachments, form metadata, signatures, optional-content state, output
  intents, annotation metadata and referenced fonts/images into one
  `FixedDocument`. `FixedDocument` gains `annotations`,
  `collect_page_resources` and `collect_page_templates`; `FixedDocumentSource`
  round-trips annotations and rebuilds the shared resource store.
- **PPTX writeback**: `PptxWriteOptions`, `write_fixed`, `write_fixed_path` and
  `write_fixed_with_report` write Fixed IR pages as slides. Paths become
  DrawingML custom geometry, text becomes editable text boxes, images are
  embedded as media, and solid or approximated gradient fills, strokes, alpha
  and transforms are carried across. A default slide master, layout, theme and
  deterministic ZIP timestamps make the output reproducible. Group clips,
  masks, blend modes, isolation, knockout, shadows, image masks/colour effects,
  annotations, page links, outline items and attachments are flattened or
  omitted and reported as downgrade diagnostics.
- **PDF image color spaces**: `ImageAsset::color_space` retains the original
  image colour space and `RawImage`/`ImageAsset::raw` retains decoded samples
  for generic images without masks or effects; the PDF writer emits device,
  ICCBased, Separation/DeviceN, Indexed, Lab, CalGray and CalRGB colour spaces
  through raw Flate images, and pass-through non-CMYK JPEG images through
  DCTDecode. Images with masks or effects, JBIG2/JPEG 2000 images, 16-bit
  grayscale JPEGs and CMYK JPEG writeback still normalize to RGB.
- **OFD signing**: `sign_package`, `sign_package_with_report` and
  `write_signed_fixed` add new OFD signatures through a `SignedValueProducer`
  (the SM2 producer is re-exported), using the core package signer for reference
  digests, `Signature.xml`/`Signatures.xml` and stamp appearances.
- **OFD page and object actions**: URI and Go-to actions on OFD pages and
  graphic units are mapped to `Page.links` link areas (using the page box or the
  object boundary), so PDF export can expose them as link annotations. Other
  OFD action kinds and trigger events remain unsupported.
- **DOCX first-page-first layout**: `ofdbox_folio_layout::layout_with_page_callback`
  reports each finalized page; single-pass documents invoke the callback while
  pagination is still in progress. Multi-pass documents (TOC, total-page
  fields or floating objects) first stabilize their page metadata without
  callbacks, then run an additional final pagination pass that streams pages
  as they are finalized. If metadata does not stabilize, final pages are
  delivered after layout as before.
  `Document::open_docx_with_page_callback` exposes this for DOCX so callers can
  render the first page before the rest of the layout finishes.
- **PPTX text reflection**: text-body `a:reflection` entries are retained on
  `ComposedShape::text_reflection` and drawn as four mirrored fade bands below
  the laid-out text; the original text layer is not duplicated. Text inner
  shadows and soft edges remain undrawn.
- **PPTX inner-shadow blur**: inner shadows now keep an offset even-odd crescent
  and add four clipped inner-edge stroke layers so non-zero blur radii soften
  the shadow; zero-offset shadows with blur are now visible. Offset crescents
  and soft-edge rings remain approximations.
- **PPTX preset pattern fills**: known DrawingML `a:pattFill` presets now
  expand into clipped tiled vector geometry (percentage dots, horizontal and
  vertical lines, grids, checks, diagonals, diamonds, bricks, confetti and
  zigzags) using the declared foreground/background colours. Density and
  confetti motifs are simplified, and unknown presets or fills whose generated
  mark count exceeds the cap keep the blended-solid fallback.
- **PPTX effect approximations**: filled-shape glows now use a zero-offset
  group shadow with a blur derived from the glow radius, and reflections are
  split into four clipped vertical bands with decreasing opacity instead of one
  flat-opacity mirrored copy.
- **OFD seal-file copy**: `SignatureInfo::seal` retains referenced OFD seal file
  bytes, and the writer re-emits them as `Sign_{n}/Seal.esl` while updating the
  signature's `Seal/BaseLoc`; seal files without readable bytes keep the
  previous metadata-only writeback.
- **OFD group-effect policy**: `OfdWriteOptions` now exposes
  `unsupported_group_policy`. The default keeps the OFD approximations for
  blend, soft-mask, isolation and knockout groups; `UnsupportedGroupPolicy::Rasterize { dpi }`
  renders affected pages through the CPU renderer and writes one full-page image.
  Pages with annotations remain on the approximation path so metadata survives.
- **PDF pattern and image residuals**: page-relative `NativeFill::Pattern` fills
  without an `origin_offset` now use the native tiling-pattern path (anchored at
  the current user-space origin via the pattern matrix) instead of approximation
  children. The hayro reader retains raw CCITT fax bytes and decode parameters on
  `ImageAsset::ccitt`; the PDF writer passes them through with
  `/CCITTFaxDecode` when no mask or colour effect forces re-encoding.
- **OFD soft shadows**: group shadows in the OFD writer now approximate blur
  with a 3x3 translucent silhouette kernel instead of a single hard-edged
  silhouette; the kernel is derived from the blur radius after the group
  transform.
- **Annotation residuals**: PDF annotation parameters now retain scalar and
  non-scalar values (arrays and dictionaries included) through writeback.
  Annotations nested under unclipped affine (translation, scaling, rotation,
  skew), opaque, normal-blend groups are written as native PDF annotations with
  transformed rectangles and appearance matrices. `DocumentSource::load_fixed_document`
  loads complete metadata, all pages and attachment bytes for conversion.
- **GPU rendering**: `WgpuBackend::diagnostics()` / `take_diagnostics()` expose
  deduplicated warnings for image decode and mask failures, empty decoded
  images and unknown future paint/blend variants. `WgpuCapabilities` adds
  `supports_soft_masks()`, `supports_knockout_groups()`,
  `supports_tiling_patterns()`, `supports_drop_shadows()` and
  `supports_isolated_groups()` helper methods without changing its public
  fields.
- **GPU rendering**: `WgpuCapture` and `WgpuBackend::create_capture_with_margin()`
  support a per-side render margin. Origins stay logical tile coordinates,
  backing target/readback allocate the padded size, and `try_wait()` / `wait()`
  return only the cropped logical tile. This keeps Gaussian shadows continuous
  across tile boundaries when the margin covers the blur radius and shadow
  offset.
- **GPU rendering**: `RenderPlan::shadow_margin_px(dpi)` and
  `WgpuBackend::shadow_margin_px(scene, dpi)` compute the conservative capture
  margin for all command shadows. GPU diagnostics now report image commands
  without a drawable size and inspect directly rendered `PreparedScene` plans
  once per plan, including `render_plan_region` and plan captures.
- **PDF optional content**: `/RBGroups` and `/ListMode` now round-trip through
  `FixedDocument::optional_content_properties` (default `/OCProperties /D`)
  and each alternate optional-content configuration. The hayro reader parses
  both, and the PDF writer emits them with the existing `/ON`/`/OFF`,
  `/Locked`, `/Order` and `/Configs` metadata.
- **PDF optional content**: optional-content groups preserve `/Intent` arrays
  (for example `View` and `Design`) through `OptionalContentGroupInfo` and the
  PDF writer. The hayro reader accepts both the single-name and array forms.
- **PDF optional content**: `OptionalContentUsageInfo` preserves the common
  `/Usage` entries through `OptionalContentGroupInfo` and the PDF writer:
  creator info, language preference, export state, print state and subtype,
  view state, user type/names and page-element subtype. The hayro reader parses
  the corresponding `/Usage` subdictionaries.
- **PDF optional content**: `OptionalContentUsageInfo` now also preserves
  `/Usage /Zoom` bounds and scalar extra entries from `/CreatorInfo` (text,
  name, number and boolean values). The hayro reader parses them and the PDF
  writer emits them with their original scalar types.
- **PDF optional content**: the PDF writer now infers missing default
  metadata for groups found in content. Groups used only by hidden content
  become default-off and their content toggles with the group state, while
  groups shared with visible content keep `/AllOff` memberships.
- **OFD annotations**: `AnnotationInfo` carries the OFD `Parameters` list, so
  `DocumentInfo.annotations` exposes the same metadata that
  `Element::Annotation` already retained. The OFD frontend reuses this field
  when building annotation elements.
- **Annotations**: `AnnotationInfo::actions` retains URI and Goto actions from
  OFD appearance objects and PDF `/A`/`/AA` action dictionaries, resolving page
  targets to page indices. The OFD writer attaches them to the first appearance
  object and the PDF writer emits them as `/A`/`/AA`; custom scalar annotation
  parameters are written to PDF and read back into `AnnotationInfo::parameters`.
- **tiny-skia rendering**: text strokes render on the tiny-skia backend,
  including stroke-only text, transformed glyphs, dash patterns and strokes
  layered after fills. The stroke style is converted from document units into
  glyph units before rasterization, so synthetic bold encoded as a thin text
  stroke renders on this backend as well.
- **tiny-skia rendering**: drop shadows now use a separable Gaussian blur
  with the same radius and sampling step as the GPU compositor instead of the
  previous 3x3 sampled spread.

### Fixed

- **Rendering**: group drop shadows render one shared silhouette across all
  backends (CPU, tiny-skia and wgpu), with the shadow offset and blur applied
  once per group, so overlapping children no longer darken overlapping shadow
  regions.
- **PDF destinations**: internal link and action destinations whose page entry
  is an indirect reference now resolve correctly instead of leaving the first
  destination argument unresolved.
- **Fixed IR**: `FixedDocumentSource` now copies optional-content groups and
  alternate configurations into `DocumentInfo`, alongside the properties it
  already exposed, so metadata on a wrapped `FixedDocument` is immediately
  available through the reader API.
- **Optional content metadata import**: `FixedDocument::import_optional_content_metadata`
  and the `DocumentSource::import_optional_content_metadata` convenience copy
  OCG group defaults, alternate configurations and properties from a source
  (for example a PDF reader) into a `FixedDocument`.
- **Transparency groups**: tiny-skia and wgpu now inherit the backdrop for
  non-isolated groups, including knockout groups; CPU uses backdrop snapshots
  for clip-only groups and layered groups, including nested non-isolated groups
  opened inside tiling or shadow sub-renders, while layers opened outside those
  sub-renders remain approximated. `WgpuCapabilities::supports_isolated_groups()`
  now returns true.
- **PDF form creation**: `FixedDocument.form_fields` and `.acroform` now
  preserve AcroForm metadata through `DocumentSource::import_form_metadata`.
  The PDF writer creates `/AcroForm` field and widget objects from that metadata,
  generates simple Helvetica/WinAnsi normal appearances for ASCII text/choice
  values and checkbox, radio and pushbutton widgets, skips native `Widget`
  annotations when form metadata is supplied, and omits `/NeedAppearances` when
  every widget has an appearance; non-ASCII text and signature fields keep it.
- **Third-party fixtures**: added regression coverage for a third-party OFD
  template package, a third-party OFD annotation-action package, a signed OFD
  package with two signatures, and a two-page soft-masked PDF. Template and
  signature fixtures round-trip through write/read; annotation actions and soft
  masks are checked in loaded Fixed IR.
- **PDF optional content**: `/CreatorInfo` extra entries now preserve nested
  arrays, dictionaries and null in addition to text, names, numbers and booleans;
  reader and writer recurse with a depth limit and deterministic dictionary key
  order.
- **OFD group opacity**: groups with opacity below one are written as OFD
  `CompositeObject` entries backed by `CompositeGraphicUnit` resources in
  `DocumentRes.xml`, so overlapping children composite as a unit instead of
  distributing opacity to each child. Group blend modes, soft masks and
  isolation/knockout states remain unrepresented; OFD forms remain unsupported.
- **OFD signature writeback**: `FixedDocument.signatures` imports OFD signature
  metadata and `SignedValue` bytes; the OFD writer re-emits the signature index,
  description XML and payloads. Rewriting invalidates cryptographic signatures and seal
  files are not copied.
- **Paint color sources**: device gray/RGB/CMYK sources now round-trip for PDF
  gradient stops (including repeating radial Type 4 channel functions), mesh
  vertices and annotation colors. Solid path and text paints also retain
  ICCBased profiles and Separation/DeviceN colour spaces with sampled tint
  transforms and write them back as page colour-space resources; reader/writer
  choose matching component counts for shading functions, mesh streams and
  annotation `/C` arrays. ICC/spot colours in gradients, meshes, annotations
  and image color spaces still normalize to sRGB. `Rgba`, `ColorSource`,
  `Shadow`, `GradientStop` and related IR values are now `Clone` rather than
  `Copy` so colour-space definitions can travel with paints.
- **Device color sources**: `Rgba` can retain an original DeviceGray, DeviceRGB
  or DeviceCMYK source. The PDF reader attaches it to solid path/text paints and
  the PDF writer emits `g`/`rg`/`k` operators again; ICC/spot and image color
  spaces still normalize to sRGB.
- **PDF output intents**: `DocumentInfo.output_intents` and
  `FixedDocument.output_intents` preserve `/OutputIntents` dictionaries and
  destination ICC profiles, with a `DocumentSource::import_output_intents`
  helper; the PDF writer emits them again. Individual paint colour spaces still
  normalize to sRGB.
- **PDF tiling patterns**: unclipped tiling groups now use their paint bounds or
  scene size as the fill region and write back as native PatternType 1
  resources instead of producing empty content.
- **PDF mesh shadings**: mesh extraction now retains up to 1,048,576 triangles
  (raised from 65,536) as `NativeFill::Mesh` for PDF writeback, so larger
  lattice and patch meshes no longer fall back to sampled-only output. Direct
  Type 1 `/sh` function shadings and type-1 shading patterns now also keep a
  64x64-vertex native triangle mesh alongside their sampled image, and mesh
  shading patterns retain their native triangle mesh for writeback.
- **Regression fixtures**: added static OFD fixtures for annotation actions,
  template pages and signature metadata, plus PDF fixtures for hidden optional
  content and alpha soft masks, with reader/render tests.
- **Annotations**: `AnnotationAction` now records its action kind, an optional
  mapped URI/Goto target and parameters, including nested arrays and dictionaries.
  PDF `/A`/`/AA` action
  dictionaries such as JavaScript and Named actions preserve those parameters
  and `/Next` chains and write back as generic action dictionaries; action-only OFD annotations
  receive a zero-size carrier path so their actions survive round-trip.

## [0.5.0] - 2026-12-25

### Added

- **IR**: `Page.templates` retains OFD template pages as background/foreground
  layers and `Page::composed_scene` composes them for rendering and export.
  Optional content round-trips through `Element::OptionalContent` and its
  `visible` flag; `FixedDocument` carries optional-content groups and
  configurations, including per-configuration `/Locked` lists.
  `Element::Annotation` keeps annotation info, parameters and appearance;
  `DocumentInfo` exposes OFD signature metadata. `SoftMask` gains a luminosity
  backdrop and transfer table, `PatternFill` records page-relative origins,
  `MeshFill` keeps explicit triangle indices, and fixed PDF metadata carries
  creation/modification dates, language and page labels.
- **OFD**: annotation indexes and descriptions are read into `DocumentInfo`
  and native `Element::Annotation` elements, with annotation page/ID fallback
  and appearance placement; OFD writer emits annotation XML and per-page
  annotation files. Template page references round-trip natively, signature
  metadata (provider, method, signing time, references, seals and signed
  values) is exposed through `DocumentInfo`, and compact OFD timestamps parse.
- **PDF**: the writer emits native link annotations and top-level annotations
  (including annotations nested under translation-only groups), document
  attachments, metadata dates/language/page labels, transparency-group forms
  and group opacity, tiling patterns and cross-format `NativeFill::Pattern`
  fills (including reflective and page-relative patterns), Type 4 Gouraud mesh
  shadings (including varying-alpha soft masks and meshes up to 65,536
  triangles), optional content including hidden content and per-configuration
  metadata, soft-mask backdrops and transfer tables, TIFF images, image colour
  effects, and composes template layers on export.
- **PDF reading**: 12/16-bit grayscale JPEG images, CMYK color-key masks and
  optional-content metadata/configurations are decoded; annotations, links,
  metadata and hidden optional content are retained; soft-mask backdrops and
  transfer functions are applied by the CPU and tiny-skia renderers.
- **GPU rendering**: full-scene compositing on the wgpu backend (#129).
  Groups with blend modes, group opacity, soft masks, knockout groups, nested
  clip stacks, tiling patterns, drop shadows, atlas-backed text and RGBA images
  are planned and composited on the GPU without falling back to the CPU
  renderer. Path and text fills/strokes support solid, linear-gradient and
  radial-gradient paint, including two-point radial shading parameter ranges
  and eccentricity.
- **GPU rendering**: reusable `WgpuCapture` targets and `WgpuReadback` buffers
  encode a tile render and its readback in one submission, with blocking
  `wait`, non-blocking `try_wait` polling, reused staging buffers, and dense
  RGBA8 output. Target/readback sizes are limited to 4096 pixels per side and
  16,777,216 pixels with explicit errors for oversized allocations. The new
  `wgpu_text_bench` modes compare fresh targets, render-only, reused-target
  render-only, fresh captures, reused captures, the CPU baseline, or all modes
  in one process (#130).
- **Documentation**: a format/IR capability matrix records read, IR, render and
  write coverage; the GPU tile report documents capture APIs, host benchmarks
  and memory/parity limits.

### Changed

- **GPU rendering**: target, readback and capture allocations are hard-capped at
  4096 pixels per side and 16,777,216 pixels, below what some devices
  previously accepted; requests above the cap now fail explicitly. Through
  `WgpuTarget::new(Size)`, a zero-sized request still clamps to a 1x1 target,
  while `from_pixels` and the capture/readback limits reject zero dimensions.
  The shared path-layer texture pool is capped at 64 MiB in addition to eight
  textures, and a frame plan rejects layer stacks whose full-target slots
  would exceed 256 MiB.
- **GPU rendering**: zoomed gradient text uses a quantized glyph raster ladder,
  remembers smaller atlas tiers when full, and evaluates clips/gradients only
  for nonzero glyph coverage, reducing zoomed GPU frame cost (#127). Target
  and capture APIs validate context ownership, row padding, in-flight starts,
  large 1024/2048 targets and readback buffer limits; 1024 capture output
  matches four 512 crops.
- **CPU rendering**: radial-shading fallback images are evaluated only for the
  visible part of the target tile while preserving the full-image sampling grid.

### Fixed

- **CPU rendering**: prepared text command bounds now use each glyph's ink box and
  stroke margin, including trailing zero-advance glyphs, so tile culling no
  longer drops the overhanging part of gradient or stroked text at some zoom
  ratios (#128).
- **GPU rendering**: path strokes now follow `StrokeStyle` (widths, butt/round/
  square caps, miter/round/bevel joins, miter limits, dash arrays and dash
  offsets) as filled outlines, and paths/clips flatten quadratic and cubic
  curves and SVG arcs at zoom-aware tolerance instead of fixed subdivisions or
  straight lines.
- **GPU rendering**: tiling patterns expand only cells intersecting the paint
  area and target viewport, return every visible cell for moderately dense
  patterns, and reject extremely dense patterns explicitly instead of drawing
  a single cell. Composite, text and image clip sampling now uses the same
  4-subsample coverage as path fills, and large drop-shadow blur radii are no
  longer clamped at 64 pixels.
- **GPU rendering**: the tile-plan cache retains its `PreparedScene` and keys
  fractional origins at full precision, and the prepared-scene fingerprint now
  includes paint, stroke, clip-rule and image transform/alpha fields, avoiding
  stale cached plans when calls share an address or change styles.
- **GPU rendering**: readback and capture poll/map failures clear in-flight
  state and unmap buffers, readbacks validate context/target ownership and the
  device `max_buffer_size`, and `WgpuBackend::capabilities()` reflects device
  limits required by the pipelines instead of returning unconditional `true`.
- **PDF**: AcroForm radio groups preserve existing appearance states and route
  selection to the matching widget; nested/translated annotations no longer
  lose native placement; template layers, image colour effects and CMYK
  color-key masks are preserved on export.
- **OFD**: template pages and annotations survive read/write round-trips;
  annotation placement handles absent boundaries and mismatched page IDs.

### Notes

- The GPU backend remains opt-in (`gpu` is off by default). Android/GLES device
  verification and reader-side integration are still pending; keep conservative
  reader gates until device evidence is collected. Known full-scene GPU limits
  are documented in the renderer README and `docs/wgpu-tile-performance.md`
  (isolated groups, per-child group shadows, tile-local shadow blur and skipped
  GPU diagnostics/tests without an adapter).
- OFD forms and general signing remain unsupported; OFD signature metadata and
  signed-value payloads are now re-emitted, although rewriting invalidates cryptographic
  signatures; PDF optional-content `/RBGroups`, `ListMode` and usage-intent metadata are not
  yet round-tripped, and some unclipped/transformed pattern and mesh output
  still uses approximation children.

## [0.4.1] - 2026-12-23

### Added

- **GPU rendering**: path fills and path strokes support linear and radial
  gradients, and text fills and strokes support solid, linear, and radial
  paints. Text strokes use real stroked glyph outlines, including line caps,
  joins, miter limits, dashes, and dash offsets, instead of a synthetic-bold
  approximation.
- **GPU rendering**: radial gradients honor explicit shading parameter
  intervals, color-cycle frequency, and eccentricity.

### Fixed

- **CPU rendering**: path strokes, text fills, and text strokes honor radial
  shading parameter intervals, color-cycle frequency, and eccentricity.
- **CPU rendering**: sampled radial shading images now map to the painted
  bounds, fixing shifted or missing gradients on paths and text away from the
  page origin.

## [0.4.0] - 2026-12-22

### Added

- **IR**: `RadialShading` exposes an OFD radial gradient's allowed circular
  parameter range and its `Repeat`/`Reflect` color-cycle frequency. It is exported
  from `ofdbox-folio-ir` and stored in the new `RadialGradient::shading` field.
- **Images**: `ImageFormat::Jpeg2000` and header-based JPEG 2000 detection.
- **PDF**: JPEG 2000 images are passed through to PDF readers that support them.

### Changed

- `LinearGradient` and `RadialGradient` gained `extend_start` and `extend_end`;
  `RadialGradient` also gained `shading`. Struct literals need the new fields.
- OFD `Extend` is applied independently of `MapType`, and non-Direct gradient
  fills are clipped to their allowed extension region.
- `RadialGradient` values that produce a repeated/reflected color cycle now use
  the circle-family parameter rather than rescaled geometry for color selection.

### Fixed

- **OFD**: radial gradients select the largest valid root inside the `Extend`
  interval, matching Suwell for Direct, Repeat and Reflect fills. The
  `Eccentricity=1.0` panel is omitted because it is outside the OFD range.
- **PDF**: radial gradients carry finite parameter ranges and `Repeat`/`Reflect`
  color cycles into Type 4 shadings, and apply the eccentricity transform to the
  shading coordinate system. Foxit and Suwell now match the OFD rendering.
- **OFD/PDF/images**: page boxes honor `ApplicationBox`; CMYK JPEG and JPEG 2000
  decoding, JPEG 2000 PDF output, GIF metadata, and redundant whole-image clip
  rectangles were corrected.

## [0.3.0] - 2026-12-21

### Added

- **PPTX**: new `ofdbox-folio-pptx` adapter and `pptx` facade feature. Supports
  package/slide order/geometry, themes and master/layout/placeholder inheritance,
  backgrounds, shape and text inheritance, preset and custom geometry, text layout
  (paragraph spacing, bullets, fields, hyperlinks, WordArt, outlines), pictures
  (including GIF, CMYK JPEG and colour effects), tables, SmartArt stored drawings,
  OLE previews, charts (column/bar, line, scatter, bubble, radar, area, stock,
  surface, pie and pie-of-pie), line-end markers, outer shadows and decorative
  effects with documented approximations.
- **Microsoft metafiles**: new pure-Rust `ofdbox-folio-metafile` crate with native
  EMF+ playback, legacy EMF/WMF GDI fallback, EMF+ clip/region/transform playback,
  hatch and texture brushes, text and glyph-index recovery, custom pen caps, WMF
  mapping modes and diagnostics for skipped/fallback records.
- **Composed IR**: `ComposedDocument`/`ComposedItem` and Composed-to-Fixed
  typesetting, including PPTX-to-OFD conversion examples.
- **OFD**: native pattern and Gouraud mesh fills are preserved by the reader and
  written by the writer; group shadows are baked into written pages; image effects,
  CMYK JPEG and 32-bit BMP handling were added.
- **Rendering**: tiny-skia outer shadows for paths, strokes, text and images; wgpu
  CPU fallback coverage for shadows, blend modes, masks, knockout groups and tiling.
- **Release**: `ofdbox-folio-metafile` and `ofdbox-folio-pptx` are now part of the
  workspace publication order.

### Changed

- `Group` in the Fixed IR gained `native_fill` plus `NativeFill`, `PatternFill`,
  `MeshFill`, `MeshPoint` and `PatternReflect`; `Group::new`/`Group::default`
  initialize it and struct literals need the field.
- PPTX approximation coverage now includes the full ECMA-376 preset geometry
  definition table, all chart kinds above, tables and SmartArt stored drawings.
- The EMF/EMF+ P2 and P3 backlog was completed with the residuals documented in
  `docs/emf-fidelity-plan.md`.

### Fixed

- **PDF**: path transforms and small matrix precision, outlined text fill/stroke,
  GIF image writing, and CMYK output handling were corrected.
- **OFD/PDF**: significant whitespace in OFD text codes, clip paths relative to
  their boundary, image-effect baking, 32-bit BMP and CMYK JPEG inputs were fixed.
- **Layout/PPTX**: PowerPoint line spacing, tab steps, percentage spacing, anchored
  trailing blanks, autofit rounding, placeholder inheritance, glyph fallback and
  overflowing text were corrected; malformed or oversized EMF+ paths no longer
  panic.

### Notes

- PPTX and metafile approximations remain explicitly documented in the README and
  `docs/emf-fidelity-plan.md`; the current 13-deck OFD package is validated and
  published.
- The final 0.3.0 tree passes workspace fmt, clippy, tests and documentation checks.

## [0.2.0] - 2026-12-18

### Added

- **PDF rendering**: `ExtGState` soft masks (`/Alpha` and `/Luminosity` form groups),
  non-normal blend modes, isolated transparency groups and knockout (`/K true`) groups
  in the Fixed IR and CPU/tiny-skia renderers; the wgpu renderer reports unsupported
  combinations and falls back to CPU where needed.
- **PDF patterns and shadings**: PatternType 1 tiling pattern templates with painted-bound
  culling, BBox/fill-path clipping, alpha, resource inheritance and isolated pattern groups;
  `TilingType` 2/3 device-pixel origin/step alignment at render time; PatternType 2
  gradient patterns for fills and strokes. Shadings support linear and concentric/ring
  radial `/Extend` bounds, non-concentric hulls, sampled Type 1 shadings, mesh Types 4-7,
  sampled/Type 0/2 function evaluation, BBox clipping and pattern strokes.
- **PDF colour**: CalGray/CalRGB, Lab/Indexed, ICC matrix/TRC and A2B0/A2B1/A2B2 Clut8/Clut16
  or lutAtoBType LUT profiles, device-colour conversion through document `/OutputIntents`,
  DeviceN Type 0/2/3/4 tint transforms and Separation alternate-space resolution.
- **PDF fonts and text**: Type 3 glyph procedures with `/Resources`, named/Differences
  encodings, `d0`/`d1` widths, bounding-box clipping and glyph clipping modes; Type0
  vertical writing mode (`Identity-V` or CMap `/WMode 1`) with `/DW2`/`/W2` metrics and
  vertical `TJ` adjustments; CID horizontal widths from `/DW`/`/W`; glyph outlines added
  to clipping paths for text rendering modes 4-7.
- **PDF images**: color-key `/Mask` arrays for uncompressed/Flate, grayscale/RGB JPEG and
  JPEG 2000 images, plus `/Decode` mapping in soft-mask image paths.
- **PDF annotations and forms**: URI/internal GoTo link areas from QuadPoints and Rect;
  Widget/text/choice/button field metadata, inherited values and default appearance
  properties; appearance stream selection and rotation; AcroForm filling through
  `fill_acroform` / `fill_acroform_with_password` and `PdfDocument::{fill_form,
  set_form_field_value, save_to_bytes}` (`lopdf-pdf` feature), generating text, choice and
  button appearances and clearing `/NeedAppearances`; reader-side value fallback for
  widgets without appearances or with `/NeedAppearances` using `/V`/`/DV`, `/DA`, `/Q`,
  `/MK`, `/DR` or page fonts.
- **PDF signatures**: detached CMS `messageDigest` verification, RSA PKCS#1 v1.5 and
  ECDSA P-256 signature verification, certificate chain validation with `/DSS /Certs`,
  embedded CRL/OCSP checks, signer/certificate metadata (validity, serials, algorithms,
  signing time), DocMDP/FieldMDP permissions and DSS `/VRI` metadata.
- **PDF metadata and structure**: outlines/destinations, attachments (including dates),
  page labels, `UserUnit` scaling, optional-content membership/configurations and
  visibility toggles, annotation metadata, AcroForm flags/calculation order/DSS metadata,
  and XMP fallbacks for Info metadata.

### Changed

- `Group` in the Fixed IR gained `mask`, `knockout` and `tiling` fields, and the IR exports
  `TilingElement` and related mask types; struct literals need the new fields (`Group::new`
  and `Group::default` initialize them).
- Tiling patterns are stored as pattern-space templates and expanded at render time rather
  than cloned into page-space tile groups during parsing.
- PDF form filling requires the `lopdf-pdf` feature; the default `hayro-syntax` reader
  remains read-only.

### Fixed

- Tiling pattern cells are clipped to their fill path and pattern BBox, honor pattern
  alpha and inherited resources, and only expand over the painted region or visible page.
- Type3 glyph widths fall back to `d0`/`d1` operands when `/Widths` is absent; signer
  certificates match by issuer/serial or subject key identifier; detached CMS digests and
  certificate chains are checked against signing time.

### Notes

- AcroForm completeness (comb/radio/list/rich-text/XFA details and preserving untouched
  appearances) and signature algorithms beyond RSA/ECDSA P-256 are recorded in
  `docs/development-plan.md` as lower-priority deferred work.

## [0.1.1] - 2026-12-17

### Changed

- **PDF**: `hayro-syntax` is now the default PDF reader and the workspace MSRV is 1.92; the
  `lopdf` reader is opt-in through the `lopdf-pdf` feature.
- **PDF**: text strings decode UTF-16BE, UTF-8 with a byte order mark (PDF 2.0) and PDFDocEncoding
  per ISO 32000-2; undefined PDFDocEncoding bytes decode to U+FFFD.

### Fixed

- **PDF**: the hayro reader reads the document outline tree, including explicit destinations
  (`/XYZ`, `/Fit`, `/FitH`, `/FitV`, `/FitR`, `/FitB`, `/FitBH`, `/FitBV`), named destinations
  from name trees and the legacy `/Dests` dictionary, `/GoTo` actions, and Unicode titles.
- **PDF**: the hayro reader reads embedded files from the `/EmbeddedFiles` name tree, preferring
  `/UF` over `/F`, decoding Flate-compressed streams and falling back to the file extension for
  the attachment format.
- **PDF**: the hayro reader reports missing and wrong passwords as `PasswordRequired` and
  `PasswordIncorrect`.

## [0.1.0] - 2026-12-15

The first release where flow layout and the DOCX reader follow the OOXML rules Word 2021
applies, and where Word-exported CJK PDFs decode their Type0 text correctly.

### Added

- **DOCX**: character-unit indents (`w:leftChars`, `w:rightChars`, `w:firstLineChars`,
  `w:hangingChars`) and the newer `w:start`/`w:end` names; line-unit spacing (`w:beforeLines`,
  `w:afterLines`) resolved against the paragraph's own single line height; `w:contextualSpacing`.
- **DOCX**: table style paragraph spacing (`w:style/w:pPr`) and conditional formats
  (`w:tblStylePr/w:pPr`, selected through `w:tblLook`, including first/last column and last
  row) applied to the cells.
- **IR**: `FloatingObject::align` (`wp:align`), `text_distance` (`distL`/`distR`/`distT`/`distB`),
  `Paragraph::mark` (paragraph-mark character style) and `ParaStyle::space_before_lines` /
  `space_after_lines`; `wrapTight`/`wrapThrough` are laid out as square wrapping.
- **OFD**: equivalent code points (em dash, fullwidth hyphen, presentation forms) so a glyph the
  font only knows under another code point is drawn.
- **Reader**: format detection by content signature instead of the file extension.
- **CI**: manual macOS and HarmonyOS workflows; the release workflow verifies before publishing
  and a manual dispatch runs against an explicit tag.

### Fixed

- **PDF**: the font cache is keyed by the font's identity as well as its embedded program. Word
  reuses one SimSun program through a simple font and a Type0 font; the shared cache made CJK
  text decode one byte at a time ("Sd,/EK/EG BRA/E" instead of "THINKING BRAIN").
- **Layout**: anchors follow the OOXML rules: paragraph-relative offsets start at the paragraph
  top for every wrap mode, `wp:align` positions the object, text distances widen the wrap band,
  a paragraph and its anchored picture move together, square pictures are pre-placed before the
  page flows so their exclusion areas exist while paragraphs break, a paragraph that reaches a
  float continues through the wrapped path, planned floats are recomputed after reflow and drawn
  once, a table cell closes the paragraph flow so its trailing space no longer inflates the row,
  and an empty paragraph line is measured with the paragraph mark's font.
- **DOCX**: `w:docDefaults` is read up to its own end tag instead of stopping at
  `w:rPrDefault`; empty paragraphs (`<w:p/>`) and their spacing are kept; adjacent paragraph
  spacing collapses to the larger value; anchored images stay with the paragraph that carries
  them; an image reference written on a start tag is found.
- **CI**: the tree passes fmt, clippy and the workspace tests on macOS too; the layout tests
  find the system faces there instead of skipping.

### Notes

- `Paragraph` gained `mark` and `ParaStyle` gained `space_before_lines`/`space_after_lines`;
  struct literals need the new fields (`Paragraph::new` and `Paragraph::plain` set them).
- MSRV stays 1.89 for the default feature set; `hayro-syntax` still needs 1.92.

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

[0.3.0]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.3.0
[0.2.0]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.2.0
[0.1.1]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.1.1
[0.1.0]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.1.0
[0.0.2]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.0.2
[0.0.1]: https://github.com/ofdbox/ofdbox-folio/releases/tag/v0.0.1
