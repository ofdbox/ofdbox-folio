# hayro migration: what the two spikes proved

Before the hayro backend landed in `crates/ofdbox-folio-pdf/src/hayro.rs`, two standalone
crates under `poc/` answered the questions that decided its architecture. The crates are
gone; this file keeps their results.

## `poc/hayro-lazy` — replace lopdf with hayro-syntax for reading

Measured on a 131.6 MB, 1658-page PDF (Windows, release build):

| step | lopdf | hayro-syntax |
|---|---:|---:|
| open | 89.3 ms, **413 MB peak** | 7.1 ms, 8.5 MB |
| open with `mmap` | — | 7.3 ms, **14.2 MB working set** |
| interpret one page | — | 1–11 ms |

Across 212 PDFs every document opened, page counts matched lopdf, and page 0 interpreted
without errors. Bridging `hayro_interpret::Device` into a folio `Scene` and rasterizing it
with `CpuRenderer` gave a median pixel difference of 0.63 % against the reference renderer;
19 of 212 pages exceeded 2 %, the worst being a page whose content is 808 tiled images with
masks and clips (26.4 %).

Conclusion: the 282 MB object model can be replaced by ~8 MB of metadata (≈0 with `mmap`).

## `poc/hayro-syntax-ir` — depend on `hayro-syntax` alone

The second spike answered whether a PDF can be converted to folio IR **without**
`hayro-interpret`, `hayro-font` or `lopdf` — only `hayro-syntax` plus `ttf-parser`.

It can, but the content interpreter has to be written from scratch: the spike implements
its own operator dispatch, graphics state, paths, images, Form XObject recursion, inline
images, `W`/`W*` clipping and `ExtGState` alpha. On a newspaper page the skipped-operator
count fell from 856 to 17, and text extraction reached 3551 characters against PyMuPDF's
3724.

### Two findings worth keeping

1. **`TypedInstruction` is private.** `hayro_syntax::content` only exposes the untyped API
   (`page.operations()` yielding `Instruction { operands, operator }`), so "depend only on
   hayro-syntax" also means owning the operator typing layer. That is why the shipped
   adapter is a hand-written interpreter over the untyped API.
2. **Complete text extraction does not imply correct glyphs.** On the newspaper page every
   glyph had a non-empty outline (`empty_glyphs=0`) yet characters were missing from the
   render. The cause is glyph-id selection for subset CID fonts — `CIDToGIDMap` versus the
   font `cmap` versus `/ToUnicode` — not missing operators or empty outlines. The shipped
   adapter resolves this by preferring the face cmap for simple fonts and by mapping
   through glyph names for wrapped CFF programs.

## Where the code went

`crates/ofdbox-folio-pdf/src/hayro.rs` is the production version of both spikes: 
`HayroPdfDocument` (from the first) plus the content-stream interpreter (from the second).
