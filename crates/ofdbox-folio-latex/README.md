# ofdbox-folio-latex

Restricted LaTeX document reader for OFDBox Folio. It maps an article-like
LaTeX subset into Flow IR; it is not a TeX engine and does not execute TeX
macros or packages.

## Supported subset

- title, author, date and `\maketitle`; sectioning headings;
- paragraphs, line breaks, inline emphasis, monospace, underline and
  super/subscript;
- `itemize`/`enumerate` lists (flat), quotes, verbatim and `lstlisting`;
- simple `tabular` with left/center/right/p-type column specifications;
- `\includegraphics` with `width`/`height`, captions, footnotes, `\url` and
  `\href`;
- `\tableofcontents`, page breaks and the common displayed-math environments;
- `\newcommand`/`\renewcommand` with required arguments and one optional
  argument default. Expansion is bounded by a depth and output budget.

Inline math (`$...$`, `\(...\)`), display math (`$$...$$`, `\[...\]` and the
`equation`/`align`/`gather`/`multline` environments) become
`ofdbox_folio_ir::Inline::Math` with the LaTeX math source, display flag and
current text style. The math crate parses and lays out that source; malformed
formulas fall back to source text with a diagnostic.

## API

```rust
use ofdbox_folio_latex::{LatexOptions, read_latex_path};

let document = read_latex_path("paper.tex", LatexOptions::default())?;
```

`read_latex` accepts a string, `read_latex_bytes` UTF-8 bytes, and
`read_latex_path` resolves relative image paths against the file's directory.
Image options support `width` and `height` in `pt`, `mm`, `cm` or `in`; a single
dimension keeps the pixel aspect ratio.

## Limits

Unsupported commands and environments are reported through Flow IR diagnostics
and their readable argument text is kept where possible. Packages, document
classes, `\input`, TeX programming, labels/cross-references, citations/BibTeX,
nested lists and floats, column layouts, and equation numbering are outside the
current scope. Macros in verbatim blocks are not expanded. Formula glyphs come
from the bundled KaTeX fonts, so CJK fallback glyphs are skipped.

The crate is licensed under MIT or Apache-2.0. Math dependencies are covered by
the repository's `THIRD_PARTY_NOTICES.md`.
