# ofdbox-folio-latex

Restricted LaTeX document reader for OFDBox Folio. It maps an article-like
LaTeX subset into Flow IR; it is not a TeX engine and does not execute TeX
macros or packages.

## Supported subset

- title, author, date, class-scaled `\maketitle` styles and `\today`; sectioning headings;
- standard `article`/`report`/`book`/`letter`/`beamer` class presets (plus
  selected article-like aliases), with 10/11/12pt, paper, landscape and
  one/two-column options; `geometry` package margins, text width/height,
  `columnsep` gap and paper options, plus `fullpage` package margins and
  page-style options applied in source order;
- common text font packages (`times`/`mathptmx`, `mathpazo`/`newpxtext`/`palatino`,
  `lmodern`, `fourier`, `libertine`, `ebgaramond`, `charter`, `bookman` and
  others) plus
  fontspec `\setmainfont`/`\setsansfont`/`\setmonofont` and CJK variants, with
  Latin fallback chains for missing glyphs;
  heading and title sizes and body baselineskip follow the standard class size tables;
- class paragraph indentation and paragraph skip for standard
  `article`/`report`/`book` classes, preamble `\setlength` overrides for
  `\parindent`/`\parskip`, and `\noindent` handling that preserves the rest of
  its line;
- common `titlesec` package options for heading alignment, family, weight and
  italic shape, plus `sectsty` per-heading styles and the style code of
  `\titleformat`/`\titleformat*`;
- standard inline font-size switches (`\tiny` through `\Huge`) and
  family/series/shape declarations (`\rm`, `\sf`, `\tt`, `\bf`, `\md`, `\it`,
  `\sl`, `\up`, `\em`, `\normalfont`), `\fontsize`/`\selectfont`, `\usefont`
  and an approximate small-caps mode within the enclosing brace group or
  paragraph; sectioning commands invoked through TeX's `\begin` resolution
  (such as `\begin{section}{Title}`) are treated as numbered headings;
- standard color commands: `\textcolor`, `\color` declarations and preamble
  `\definecolor` definitions with `RGB`/`rgb`/`HTML`/`gray`/`cmyk` models,
  common base color names plus a few common SVG/dvips names and two- or
  three-part `!` mixes; color follows brace groups and paragraphs;
- table `\rowcolor`/leading `\cellcolor` backgrounds and block-level
  `tcolorbox`/`mdframed`/`framed` environments with common background, title
  and border options;
- `fancyhdr` header/footer styles (`\fancyhead`/`\fancyfoot`, `\lhead`/`\chead`/
  `\rhead`/`\lfoot`/`\cfoot`/`\rfoot`, `\fancyhf`), `\thepage`,
  `\headrulewidth`/`\footrulewidth`, `\pagestyle{plain|empty|fancy|fancyplain}`,
  `\thispagestyle` before body content, named `\fancypagestyle` definitions and
  `\fancyplain`; `E`/`O` parity qualifiers populate odd/even header and footer
  sets, and `\fancyhf` accepts `H`/`F` area filters; running marks from
  `\markboth`/`\markright`/`\markleft` feed `\leftmark`/`\rightmark` through
  multi-pass layout;
- beamer `\begin{frame}`/`\frame`, `\frametitle`, `\titlepage` and
  `\tableofcontents`, with each frame starting a slide;
- section, figure, table and equation numbering, document-local
  `\label`/`\ref`/`\eqref` (including forward references), and numbered
  table-of-contents entries; preamble `\setcounter{secnumdepth}` limits which
  heading levels display numbers, and heading title arguments may span lines;
- paragraphs, line breaks, inline emphasis, monospace, underline,
  super/subscript, common text symbols and logos (`\LaTeX`, `\TeX`,
  `\textbackslash`, ellipses, bullets, quotes and currency marks), common
  diacritic commands (acute, grave, circumflex, diaeresis, tilde, cedilla,
  caron, breve, double acute, ring, ogonek, dot, dot below and macron below),
  and special letters (`\i`, `\j`, `\o`, `\aa`, `\ae`, `\oe`, `\ss`, `\l`);
  accents are composed to precomposed Unicode where possible; line-break
  optional spacing and `*` variants are consumed without leaking text;
- common inline box commands (`\makebox`, `\framebox`, `\raisebox`, `\parbox`,
  `\fbox`, `\colorbox`, `\fcolorbox`) consume their dimension, optional and
  color arguments and preserve the box text;
- nested `itemize`, `enumerate` and `description` lists with optional item
  labels, enumitem-style `label`/`start`/`resume` options and preamble
  `\setlist`; `multicols`/`multicols*` local column regions with a column
  count and `geometry` `columnsep` gap (starred regions keep the final page
  unbalanced; a trailing optional heading is ignored); quotes, verbatim and
  `lstlisting`;
- `tabular`, `tabular*`, `tabularx` and `longtable` with `l`/`c`/`r`/`X`
  and `p`/`m`/`b` column specifications, column widths, horizontal rules
  (`\hline`, `\toprule`, `\midrule`, `\bottomrule`), `\multicolumn` and
  `\multirow`; natural-width single-column `\multicolumn` and `\multirow`
  `*`-width cells content-size their fixed-width column in auto-width tables
  (promoted columns still take part in width fitting); local table/paragraph
  setup lines such as `\def\arraystretch`, `\tabcolsep` and `\leftskip` are
  consumed without leaking text;
- `calendar.sty`-style `calendar` environments rendered as a seven-column day
  grid with weekday headers, per-day date cells and scriptsize activities;
- `\includegraphics` for local raster and PDF images with `width`, `height`,
  `scale`, `keepaspectratio`, `angle`, `trim`, `viewport`, PDF `page`
  selection, `\graphicspath`, extension probing, captions, footnotes, `\url`
  and `\href`; numbered `figure`/`table` captions (including `figure*`/`table*`),
  `subfigure`/`\subcaption`, `\captionof` (including inside `center`) and
  subfigure labels; adjacent subfigures with explicit widths are grouped into
  horizontal rows; adjacent `minipage` environments are grouped into rows when
  they fit, while standalone or tall minipages are flattened to sequential
  flow; `wrapfigure`/`wraptable` become square-wrapping floats anchored to the
  following paragraph;
- hyperref external `\url`/`\href` colors from package options and
  `\hypersetup`, plus `pdfinfo`/common `pdf...` metadata keys for title, author,
  subject, keywords, creator and creation/modification dates;
- `\tableofcontents`, page breaks and the common displayed-math environments
  (including `eqnarray`/`eqnarray*`), including environments that begin after
  paragraph text; text following their `\end` is preserved;
- recursive `\input`/`\include` file inclusion relative to the including file,
  with extension probing, cycle/depth/total-size limits and relative images
  inside included files resolved against the included file's directory;
- `\newcommand`/`\renewcommand` with required arguments and one optional
  argument default. Expansion is bounded by a depth and output budget;
- page-mark commands (`\markboth`, `\markright`, `\markleft`) and bibliography
  print commands (`\printbibliography`, `\bibliography`, `\bibliographystyle`,
  `\addbibresource`, `\nocite`) as metadata no-ops; bibliography entries and
  citations are still not resolved.

Inline math (`$...$`, `\(...\)`), display math (`$$...$$`, `\[...\]` and the
`equation`/`align`/`gather`/`multline`/`eqnarray` environments) become
`ofdbox_folio_ir::Inline::Math` with the LaTeX math source, display flag and
current text style. Display math found inside a paragraph or list item is
emitted as a separate centered display block, splitting the surrounding text.
`eqnarray`/`eqnarray*` rows are rewritten to `align`/`align*` so they use the
same math engine. Display math in `equation`, `align`, `gather`, `multline` and
`eqnarray` is numbered by the reader; `\tag`/`\notag` remain in the retained
math source, and labels bind to the equation (or to the last numbered row of a
multi-row alignment). The math crate parses and lays out that source; malformed
formulas fall back to source text with a diagnostic.

## API

```rust
use ofdbox_folio_latex::{LatexOptions, read_latex_path};

let document = read_latex_path("paper.tex", LatexOptions::default())?;
```

`read_latex` accepts a string, `read_latex_bytes` UTF-8 bytes, and
`read_latex_path` resolves relative image paths against the file's directory;
the facade's `Document::open_path` does the same for `.tex` paths. Images may be
specified as `width` or `height` in `pt`, `mm`, `cm`, `in`, `pc`, `bp`, `em`,
`ex` or `px`, as a fraction of `\textwidth`, `\linewidth`, `\columnwidth`,
`\textheight`, `\paperwidth` or `\paperheight`, or as a `scale` factor; a single
dimension keeps the pixel aspect ratio, and `keepaspectratio` fits both
dimensions inside their box. Unscaled raster images use 96 DPI as their
intrinsic size, matching the layout default. `\graphicspath` and extensionless
image names (trying common raster extensions) are supported.
`figure` and `table` placement options are stripped, and captions in those
environments are prefixed with a document-local `Figure N:` or `Table N:`.

Local PDF files are rasterized page by page through the existing PDF/CPU
renderer stack; `page=N` selects a 1-based page, and the default is page 1.
Embedded font programs that the PDF reader cannot decode fall back to the
bundled KaTeX Main faces, so Type 1 text remains visible. The
`pdf-images` and `image-options` crate features are enabled by default.

For raster images, `angle` supports multiples of 90 degrees (positive values
rotate counter-clockwise), `trim` and `viewport` crop the image before scaling,
and `clip` is accepted. Missing, unreadable, remote or unsupported images are
reported as Flow IR diagnostics and leave an `[image unavailable: ...]`
placeholder in the text. Local EPS and SVG images are not decoded yet, and
arbitrary rotation angles are reported and ignored.

## Limits

Unsupported commands and environments are reported through Flow IR diagnostics
and their readable argument text is kept where possible. Optional spacing after
`\\` is consumed but not applied to layout, and text after a non-math
environment's `\end` on the same line is discarded. Tabbing commands such as
`\=` and `\>`, and the `\t` tie accent, remain unsupported. Text styles declare
Latin fallback families (`Times New Roman`, `Arial`, `DejaVu Sans` and
`DejaVu Serif`) and resolve missing glyphs through those fallbacks when
available; if no available font covers a character, layout reports a missing
glyph. Package loading, TeX
programming, citations/BibTeX, custom document classes, nested floats, and page
references are outside the current scope; hyperref support covers external link
text colors and PDF metadata, while link borders, bookmarks, `pdfusetitle`,
producer metadata and internal or citation link colors are not modeled;
unknown classes produce a diagnostic and keep only generic paper/font options. Class and `geometry` handling covers common options rather
than full package semantics, and beamer themes, overlays, columns and vertical
centering are approximated. Article/report classes get a centered page-number
footer; a `\pagestyle{plain|empty}` before body content selects or suppresses it. `fancyhdr`
styles are modeled as one shared set of left/center/right header and footer
slots, `\thepage`, rule widths and running marks; `E`/`O` parity qualifiers and
`H`/`F` area filtering populate even/odd sets, and a `\pagestyle`/`\thispagestyle`
switch before body content can set the global or first-page style. Switches
after body content begins, independent named fancy styles, mark carry-over onto
pages with no new marks and field-specific character styling are approximated
or not modeled. Book heading pages remain unmodeled. Local `multicols`/`multicols*` regions
flow whole blocks and never split a block across columns; a block taller than
a column, unsupported column content (notes, nested columns, page breaks, TOC
or floats), or a region inside page-level columns, table cells or other frames
falls back to one column with a Geometry diagnostic. `\columnbreak` and the
trailing optional heading are ignored rather than forced. A `multicols`
region that begins an existing list redistributes that list's items into
columns and continues the surrounding numbering; `\item` commands in a
`multicols` elsewhere are not resolved. Figure placement
options are accepted but floats
are laid out in reading order, except `wrapfigure`/`wraptable`, which are
approximated as square-wrapping floats anchored to the following paragraph.
Adjacent `minipage` environments are grouped into rows when practical;
standalone or tall minipages are flattened to sequential flow, and tall rows
still cannot split across pages. Subfigures with explicit widths are grouped into
horizontal rows with an approximate inter-cell gap; `\hfill` spacing and other
horizontal glue are not measured precisely. `\captionof` is handled for
figure/table captions. Tables cover common column widths, horizontal
rules, `\multicolumn` and `\multirow`; plain `tabular`/`longtable` use
content-driven natural widths while `tabular*`/`tabularx` keep their declared
widths. Captions are upright and class-scaled; `\multirow` cells vertically
center across their spanned rows when the merge fits on one page. Nested
tables, partial `\cline` rules, full `tabularx` width distribution details and
complete vertical-rule placement are approximated. A natural-width
single-column `\multicolumn` or `\multirow` `*`-width cell promotes its
fixed-width column to a content-sized column in auto-width tables; promoted
columns still take part in width fitting, and mixed fixed and natural cells in
one column are approximated. Local table and paragraph
setup lines such as `\def\arraystretch`, `\tabcolsep` and `\leftskip` are
consumed but not applied. The `calendar` environment
supports `\StartingDayNumber`, `\day`, `\BlankDay`, `\daysep` and
`\finishCalendar`; `\daysep` is approximated as an em dash, and the package's
double header rules and date-header minipages are not reproduced exactly.
Nested lists, optional item labels, enumitem-style
`label`/`start`/`resume` and preamble `\setlist` are handled; other enumitem
options are ignored and label formatting is flattened. Includes read at most
16 nested levels and 4,000,000 characters, report missing/cyclic/oversized
files as diagnostics and are skipped; filenames are not macro-expanded,
`\includeonly` is not evaluated and `\include` does not force page breaks.
Text families come from selected font packages or fontspec family commands;
standard inline size switches and style declarations are applied within a
brace group or paragraph, but declarations do not carry across paragraphs.
`\fontsize`/`\selectfont` sets the run size and `\usefont` maps common
family/series/shape codes approximately, but neither recomputes the paragraph
baselineskip; small caps are approximated by uppercasing lowercase letters at
80% of the current size rather than using a font's real small-caps feature. Color support covers
`\textcolor`, `\color`, preamble `\definecolor`, common base color names plus a
few common SVG/dvips names, two- or three-part `!` mixes and
`RGB`/`rgb`/`HTML`/`gray`/`cmyk` models; `\colorlet`, arbitrary package
color-name sets, other models and colors on fields are not modeled. Table
`\rowcolor` and leading `\cellcolor` commands apply cell shading; `tcolorbox`,
`mdframed` and `framed` environments become square bordered blocks with common
background, title and border options. Inline box commands preserve their text
but ignore widths, raised baselines, frames and background colors. Page
background colors, rounded corners, gradients, shadows and advanced box
options are not modeled. Math fonts remain the bundled KaTeX set. For `article`, `report`, and `book`,
paragraph indentation follows the standard-class defaults (15pt/17pt/1.5em for
10/11/12pt, or 1em in two-column mode); a preamble `\setlength` can override
`\parindent` and `\parskip`, using only the base dimension of a value with
`plus`/`minus` components. Indentation is suppressed after headings and most
block boundaries, and `\noindent` is recognized at the start of a line;
environment-specific indentation rules are approximated. Common `titlesec`
package options configure heading alignment, family, weight and italic shape;
`sectsty` per-heading styles and the style code of `\titleformat`/
`\titleformat*` are applied, but labels, separators, uppercase transforms,
`\titlespacing` spacing and titlesec size/spacing package options are not
modeled. `\today` uses the
native clock in UTC
with English month names on native targets and is unavailable on wasm32. Macros in verbatim blocks are not
expanded. Formula glyphs come from the bundled KaTeX fonts, so CJK fallback
glyphs are skipped.

The crate is licensed under MIT or Apache-2.0. Math dependencies are covered by
the repository's `THIRD_PARTY_NOTICES.md`.
