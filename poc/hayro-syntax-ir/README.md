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

## Real corpus pages

After adding path/image operators and simple-font loading, the spike was run on real
PDFs from `../pdf_export`:

| PDF | text runs | paths | images | scene build | render |
|---|---:|---:|---:|---:|---:|
| `测试.ofd.pdf` page 0 | 560 | 24 | 0 | 1.7 ms | 12.3 ms |
| `ReaderManual.pdf` page 0 | 51 | 0 | 0 | 1.2 ms | 5.6 ms |
| `renminribao20200101.pdf` page 0 | 3502 | 7 | 3 | 10.2 ms | 54.6 ms |

Type0/Identity-H text is extracted and positioned correctly (e.g. `保函编号`,
`数科OFD文档处理软件`); path fills/strokes and basic image XObjects are painted.
The newspaper page still misses characters from unsupported simple fonts and form
XObjects, and the map/seal style pages lose images that are nested in form
XObjects, inline images or use SMask/CMYK.

The executor is now recursive: Form XObjects are re-entered with their own
`/Resources` and `/Matrix`, and inline images (`BI`/`ID`/`EI`) are turned into image
elements as well. The sampled pages above do not use Form content on page 0, so the
counts are unchanged; the recursion is exercised by other pages in the corpus.

`W`/`W*` clipping and ExtGState fill/stroke alpha (`/ca`, `/CA`) are implemented;
skipped operators on the newspaper page dropped from 856 to 17 and on
`测试.ofd.pdf` from 104 to 0. Soft masks and blend modes are counted but not
applied yet.

### Text extraction is complete, glyph rendering is not

On `renminribao20200101.pdf` page 0 the extracted text is essentially complete
(3551 chars vs 3724 in PyMuPDF; only whitespace/newlines and three private-use
codepoints differ). All glyphs also have non-empty outlines (`empty_glyphs=0`),
yet the rendered image still misses characters. This points at font mapping /
glyph-id selection for subset CID fonts (CIDToGIDMap vs the font cmap vs
ToUnicode), not at missing operators or empty outlines. The next step is to
record per-font CID mapping mode and verify glyph ids against ToUnicode.

Remaining gaps for a real backend: soft masks, Type3,
ICC/CMYK/Indexed colour spaces, shadings/patterns, encrypted docs and a complete
simple-font encoding implementation.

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
