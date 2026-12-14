# Composed IR

Status: implemented in `crates/ofdbox-folio-ir/src/composed.rs`, typeset by
`ofdbox_folio_layout::layout_composed`. Branch `feat/pptx-support`.

This document freezes the contract for the third model in the library. It is the
reference for adapters (`ofdbox-folio-pptx` and any future presentation format)
and for anyone tempted to widen Flow or Fixed IR instead.

## 1. Why a third model

The library had two models:

- **Flow IR** — reflowable: content and order, no position, lengths in twips.
- **Fixed IR** — typeset: glyph ids and positions, paths, cached pages, in mm.

Presentation formats fall between them. A slide is a **fixed canvas whose text
regions still flow**: the page size, every shape's position, and the z-order are
final, but the text inside a box has not been broken into lines or glyphs yet.

Neither existing model can hold that:

- Flow IR has no drawing primitives at all (no path, no fill), so a slide's
  shapes and decorations cannot be expressed.
- Flow IR with a "page break at the end of each slide" does not work: a page
  break is a hint to the paginator, and content that overflows silently turns one
  slide into two pages, shifting every later page number, link and outline entry.
- Fixed IR is already typeset. Building it directly from a `.pptx` would work for
  rendering, but nothing could be written back or edited, and every format would
  duplicate the "text inside a rectangle" logic.

So Composed IR exists: positioned pages, flowing content inside boxes, one
typesetting step away from Fixed IR.

## 2. The ladder and its invariants

```text
Flow IR ──compose──► Composed IR ──typeset──► Fixed IR ──► render / OFD / PDF
(twips)              (mm canvas +            (glyph positions)
                      flow boxes)
   ▲                        ▲    │
   │                        │    └──► PPTX / ODP / UOF-P writer
   │                        │
   └── DOCX / ODT / MD      └── PPTX / ODP / UOF-P / WPS DPS
```

1. **Compose may add pages.** Laying a flow document out as a deck decides how
   many slides it takes; splitting content into a continuation slide is a
   composition decision.
2. **Typeset preserves the page count exactly.** `layout_composed` returns the
   same number of pages it was given. A box whose text does not fit shrinks,
   overflows, or is reported — it never becomes a second page. The PPTX standard
   makes the same choice (`a:normAutofit` exists precisely so a slide does not
   grow).
3. **One way only.** Composed keeps no back-reference to Flow, and Fixed keeps
   none to Composed. Writers consume the model they are given.
4. **No inheritance in the model.** Theme colours, master/layout shapes,
   placeholder text styles and every other cascade are resolved by the adapter
   *before* it builds Composed IR, exactly as the DOCX adapter flattens the
   OOXML cascade into direct formatting. This is what lets shallow-inheritance
   formats (ODP, UOF-P, WPS) use the same types.

## 3. Units

Geometry is millimetres (`f64`), like Fixed IR. The content of a `FlowBox` is
`flow::Block`, which is twips. This is the only place in the library where the
two units meet, and the conversion happens once, inside `layout_composed`.

Each format converts its own unit on the way in; no format unit enters the
model:

| Format | Native geometry unit | Native text size unit | Conversion |
|---|---|---|---|
| PPTX | EMU (1 in = 914400) | 1/100 pt | `mm = emu / 36000` (exact); `twips = sz / 5` |
| ODP | `cm`/`mm`/`in`/`pt` suffix | `pt` with percentage | parse suffix, `mm` direct; `twips = pt * 20` |
| OFD | mm | mm | direct |
| PDF | pt (1/72 in) | pt | `mm = pt * 25.4 / 72` |
| DOCX | twip, EMU inside DrawingML | half-points | twips direct |

Tolerances, to be asserted by tests rather than by bit equality:

| Quantity | Source precision | Stored as | Write-back error |
|---|---|---|---|
| position, size, line width | 1 EMU = 0.0000278 mm | mm `f64` | ±1 EMU after `round(mm * 36000)` |
| font size | 1/100 pt | `Twips` (1/20 pt) | ±0.025 pt (5× coarser) |
| gradient stop, spacing percent | 1/1000 % | `f64` 0..1 | none |
| angle | 1/60000 degree | `f64` radians | ±1 unit |
| colour alpha | 1/1000 % | `u8` | ±1/255 |
| baseline shift, letter spacing | 1/100 pt | **no field** | lost (see §7) |

`emu → mm → emu` is exact after rounding for every value a presentation may
contain (the largest permitted slide is 56 in = 51 206 400 EMU, far inside the
range where `f64` carries every integer).

## 4. The model

```text
ComposedDocument
  metadata, styles, pages, outline, resources, report

ComposedPage
  size (mm), background (Paint), items (z-order), label

ComposedItem = Group | Shape | Image | Flow | Table
  Group  { transform, clip, opacity, children }
  Shape  { geometry, transform, fill, stroke, rule, text: Option<FlowBox>, link }
  Image  { asset, rect (source crop, mm), transform, alpha, link }
  Flow   (FlowBox)
  Table  { table, transform }                    # not typeset yet

FlowBox
  extent (mm), transform, insets, anchor, wrap, autofit, writing_mode,
  columns, blocks: Vec<flow::Block>, link
```

Design notes worth keeping:

- **`ComposedItem::Shape` is boxed.** A shape carries a paint, a stroke and
  optionally a whole text box, so the unboxed variant would make every item that
  large. `flow::Block::Floating` is boxed for the same reason.
- **`FlowBox::extent` + `transform`, not a rectangle in page space.** The box has
  its own local space (`0,0 .. extent`), so rotation, group scaling and shape
  nesting compose the same way Fixed IR transforms do. Inside a shape, the box's
  transform is relative to the shape's local space, which is how PresentationML's
  `p:txBody` behaves.
- **`Geometry` resolves to a `Path`.** `Rect`, `RoundRect` and `Ellipse` are
  conveniences that avoid rebuilding four-point paths in every adapter; a
  `Geometry::Path` carries anything a preset or custom geometry produced.
- **`anchor` reuses `flow::VerticalAlign`.** Same semantics as a table cell, so
  no new enum. PowerPoint's `just`/`dist` anchoring is not representable yet and
  degrades to top with a diagnostic.
- **`Autofit::{None, Shrink, Grow}`** mirrors `noAutofit`/`normAutofit`/
  `spAutoFit`. `Shrink` is implemented by re-typesetting the box at decreasing
  text scales; `Grow` currently affects only the box used for anchoring, because
  the model does not yet express "this shape resizes itself".
- **`Insets` is millimetres and a named type.** `flow::Margins` is twips and
  integer, so it cannot be reused here.

## 5. How a box is typeset

`layout_composed` turns each `FlowBox` into a one-section `FlowDocument` whose
page is the box (page size = extent, margins = insets) and runs the existing page
engine on it. Paragraphs, tab stops, bullets, tables, justification, CJK line
breaking and font fallback therefore behave identically to DOCX output without a
second text engine.

Known costs and side effects:

- **Font resolution repeats per box.** The page engine builds a font store per
  call, so a slide with ten text boxes parses the same font ten times. A shared
  font cache is the obvious follow-up; it changes the layout crate's internals,
  not this contract.
- **Text order in the page text layer** follows the item order, which for a
  presentation is z-order. That matches PowerPoint's own selection order and is
  deliberate.
- Resource ids from the nested document are re-homed into the outer document's
  `ResourceStore`, so two boxes that used "font id 1" cannot collide in PDF/OFD
  output.

## 6. Format mapping (PPTX, exemplar for the family)

| PresentationML | Composed IR |
|---|---|
| `p:sldSz` | `ComposedPage::size` (mm) |
| `p:bg` / `p:bgPr` / `p:bgRef` | `ComposedPage::background`, or an item for complex fills |
| `p:sp` | `Shape` (geometry from `prstGeom`/`custGeom`, `text` from `p:txBody`) |
| `p:pic` | `Image` (crop from `a:srcRect`) |
| `p:grpSp` | `Group` (`chOff`/`chExt` → transform) |
| `p:graphicFrame` / `a:tbl` | `Table` (not typeset yet) |
| `p:txBody` | `FlowBox` (`bodyPr` → extent/insets/anchor/wrap/autofit, `a:p` → blocks) |
| `a:hlinkClick` | `Shape::link` / `FlowBox::link` (run-level links stay `flow::Inline::Link`) |
| master, layout, theme, `clrMap`, `txStyles`, `p:style` | resolved by the adapter; nothing reaches the model |

The same table holds for ODP (`draw:page`, `draw:frame`, `draw:text-box`), UOF-P
and WPS DPS with different element names; none of them needs a model change,
because the model only carries resolved values.

Out of scope for the model, by decision (not by omission):

- effects (shadow, glow, soft edge, reflection, 3D) — needs a new IR capability
  and a prepared-scene primitive, see `docs/development-plan.md` Phase 4;
- pattern and picture fills — a picture fill is expressible as a clipped group,
  a pattern fill is not;
- charts, SmartArt, OLE, media — adapters degrade them to a placeholder frame
  plus a diagnostic (SmartArt can later use the cached drawing part);
- animations and transitions — no temporal model anywhere in the library;
- notes pages and comments.

## 7. Known gaps in the surrounding model

These are recorded here so an adapter author knows what will not survive a
round-trip:

- **Baseline shift** (`a:rPr@baseline`, `w:position`) — `flow::TextStyle` has
  `superscript`/`subscript` booleans, so an arbitrary percentage collapses to
  three states.
- **Letter spacing** (`a:rPr@spc`, `w:spacing`) — no field; the adapter can only
  bake it into glyph advances, which is lossless for rendering and lost on write.
- **Character scaling** (`w:w`) — no field.
- **Paragraph spacing in lines** (`w:beforeLines`) — no field; the DOCX adapter
  currently ignores it.
- **Vertical writing** — carried in the model, laid out horizontally.

Each of these is a Flow IR change, which is why they are documented rather than
implemented in this branch.

## 8. Changing Flow IR

Composed layout reads Flow IR in three places. When `flow.rs` changes, check them
in this order — only the first is silent:

| Flow IR change | Where it lands | Failure mode if missed |
|---|---|---|
| A length field added to `ParaStyle` (indent, spacing, tab stop) | `scale_para_style` in `layout/src/composed.rs` | **silent**: a shrunk box keeps full-size spacing and overflows again |
| A length field added to `TextStyle` (letter spacing, character scaling) | `scale_text_style` | **silent**: shrunk text keeps full-size tracking |
| `PageSetup` gains a field | the `PageSetup` literal in `typeset_box_at` | compile error |
| `layout_with` signature or `LayoutOptions` changes | `typeset_box_at` | compile error |
| `LineSpacing` gains a variant | `scale_para_style` | compile error on the match, or silently unscaled |
| New `Block` variant | `scale_block`; anything else falls through to the page engine | compile error on the match's exhaustiveness |

Two behavioural dependencies are worth knowing as well:

- A box is typeset by the page engine, so a change to vertical rhythm
  (paragraph spacing, line height, spacing collapse) changes how slides look
  without any change to this crate. Re-run `cargo test -p ofdbox-folio-layout
  --test composed` after such a change.
- `Paragraph`/`Block` values reaching the model are assumed already normalised by
  the adapter, exactly as the DOCX adapter flattens the OOXML cascade.

## 9. Adding a page to a deck

The model is built by the adapter; there is no builder API beyond constructors.
A minimal page with a background and one text box:

```rust
let mut page = ComposedPage::new(Size::new(338.667, 190.5));
page.background = Some(Paint::Color(Rgba::from_rgb(0x1f, 0x4e, 0x79)));

let mut title = FlowBox::new(Size::new(288.0, 30.0), vec![Block::Paragraph(p)]);
title.transform = Matrix::translate(25.4, 20.0);
title.anchor = VerticalAlign::Center;
page.items.push(ComposedItem::Flow(title));

document.push_page(page);
```

Typesetting is then `layout_composed(&document, &mut fonts)?`, and the result is
a `FixedDocument` the existing reader, renderer and OFD/PDF writers already
accept.
