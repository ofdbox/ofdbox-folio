# ofdbox-folio-math

RaTeX-backed math layout for OFDBox Folio. `layout_math` parses a LaTeX math
fragment with `ratex-parser`, lays it out with `ratex-layout`, and converts the
resulting display list into Flow/Fixed IR vector elements.

## API

```rust
use ofdbox_folio_ir::Rgba;
use ofdbox_folio_math::layout_math;

let math = layout_math("x_i + \\frac{1}{2}", false, 11.0 / 2.834_645, Rgba::BLACK)?;
println!("{} x {} (depth {}) mm", math.width, math.height, math.depth);
```

The input `font_size` is the base em size in millimetres. `MathBox::elements`
are positioned relative to the formula's top-left corner; the caller places
them at `baseline - height` so inline formulas sit on the text baseline. The
layout uses the returned width, height and depth for line breaking and line
height.

Glyphs are converted to vector outlines using the KaTeX TTF fonts embedded by
`ratex-katex-fonts`; no system TeX installation or runtime font lookup is
needed. Math output is therefore vector paths and is not part of the text
layer. Characters outside those fonts, including CJK fallback glyphs, are
skipped. The parser/layout crates disable RaTeX's optional `mhchem` feature.

`layout_math` returns `MathError` for invalid source, layout limit failures and
non-positive/non-finite font sizes. The layout engine reports such errors as
`DiagnosticCode::Unsupported` and falls back to rendered source text.

## License

OFDBox Folio is licensed under MIT or Apache-2.0. RaTeX is MIT-licensed and its
bundled KaTeX fonts are licensed under the SIL Open Font License 1.1; see the
repository's `THIRD_PARTY_NOTICES.md`.
