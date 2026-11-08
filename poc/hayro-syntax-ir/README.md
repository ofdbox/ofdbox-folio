# hayro-syntax-only PDF -> folio IR spike

Standalone proof that a PDF can be turned into `ofdbox-folio-ir` **without
`hayro-interpret`, `hayro-font` or `lopdf`** — only `hayro-syntax` plus `ttf-parser`.

It answers the question: *can we depend only on hayro-syntax and convert objects
directly into our IR?* — yes, but we must own the content interpreter; see below.

## What it implements

- `Pdf::new` + page tree + `page.resources().fonts` (lazy hayro-syntax objects);
- Type0 / Identity-H fonts, embedded `/FontFile2` TrueType, `/CIDToGIDMap`
  (Identity or stream) and `/ToUnicode` CMaps (`bfchar`, `bfrange`);
- untyped content operator dispatch for:
  `q`, `Q`, `cm`, `BT`, `ET`, `Tf`, `Tm`, `Td`, `TD`, `T*`, `TL`, `Tc`, `Tw`,
  `Tz`, `rg`, `g`, `Tj`, `TJ`, `'`, `"`;
- builds folio `FontAsset`, `GlyphRun` (glyph ids, x, advance, clusters), `TextElement`
  and a `Scene`, then rasterizes it with the existing `CpuRenderer`.

Everything else (paths, images, colours other than RGB/gray, clip, transparency,
Type3, simple fonts, encrypted docs) is intentionally out of scope for this spike.

## Run

```powershell
cd poc/hayro-syntax-ir
cargo run --release -- sample.pdf 0 syntax-ir.png
```

`sample.pdf` is a small generated PDF (PyMuPDF, subset Arial, Type0/Identity-H,
two lines of text). It is only a fixture.

## Result

```
opened 1 pages in 67µs
scene 141.1x70.6 in 0.9ms: text_runs=2 glyphs=46 skipped=0
render in 1.4ms
text item: "Hello Hayro IR!"
text item: "Second line with numbers 12345."
```

The rendered output is visually identical to the source PDF at 96 dpi.

## Important API finding

`hayro_syntax::content::TypedInstruction` is **private** in hayro-syntax 0.9.
Only the untyped API is public:

- `page.operations()` -> `UntypedIter` yielding `Instruction { operands, operator }`;
- `instruction.operands()` -> iterator over borrowed `Object`s;
- `Operator` derefs to `[u8]`.

So "only hayro-syntax" means we also write the operator dispatch/typing layer.
This spike is exactly that layer for the text subset.

## Implication for the migration

- Feasible: object/page/font-stream access and font bytes/CMaps are all available
  without hayro-interpret; the spike builds proper `TextElement`s and renders them.
- Cost: we must reimplement the PDF interpreter (graphics state, paths, images,
  colour spaces, shading, patterns, clipping, transparency) on top of the untyped
  operator API — or port our existing `ofdbox-folio-pdf` frontend from lopdf to
  hayro-syntax.
- The hayro-interpret `Device` bridge remains the cheaper route for complex pages
  until that interpreter surface is ported.
