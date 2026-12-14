# PPTX (PresentationML) support: IR gap analysis

Status: analysis only, no implementation. Branch `feat/pptx-support`, worktree
`../folio-pptx`.

> Progress (later than this analysis): Composed IR and `layout_composed` are in
> `ofdbox-folio-ir`/`ofdbox-folio-layout`, and `ofdbox-folio-pptx` reads the
> package, the presentation part and the slide shape tree (autoshapes,
> connectors, groups, solid/gradient fills, strokes). Pictures, tables, charts,
> text bodies and master/theme resolution are still open. See
> [composed-ir.md](composed-ir.md) for the model and its contract.

This note answers one question: **what stands between the current Folio IR stack and a
usable `.pptx` reader/writer, and where are the hard parts?** It inventories what the IR
already expresses, describes the parts of the PresentationML standard that matter here,
maps the two against each other, and ranks the resulting difficulties.

Sources inspected for this note:

- `crates/ofdbox-folio-ir/src/{fixed,flow,paint,path,text,asset,geometry,source,meta}.rs`
- `crates/ofdbox-folio-layout/src/{lib.rs,engine/font.rs,engine/linebreak.rs,engine/tables.rs}`
- `crates/ofdbox-folio-render/src/prepared.rs` (render command surface)
- `crates/ofdbox-folio/src/reader.rs` (format dispatch)
- ECMA-376 / ISO-IEC 29500 Part 1 §19.3 (PresentationML), §20.1 (DrawingML shapes),
  §21.1 (DrawingML text bodies), plus the placeholder/getting-started material cited
  in the text below.

---

## 0. Three different things called "PPT support"

They land on different parts of the pipeline, so they must be chosen deliberately:

| # | Capability | Input → output | IR involved | Cost |
|---|---|---|---|---|
| A | **Read / render / convert** | `.pptx` → Fixed IR → bitmap / OFD / PDF | Fixed IR only | large but well-bounded |
| B | **Round-trip editing** | `.pptx` → model → `.pptx` | needs a *new* presentation model | very large |
| C | **Author a deck** | Flow IR → slides → `.pptx` | Flow IR + a slide-shaped layout | medium |

A and C can reuse almost everything; B is a separate product decision (it needs shape
identity, placeholders, ids and untouched-part preservation, which Fixed IR deliberately
does not carry). This note is written so A can start immediately and C stays reachable.

---

## 1. What the current stack provides

### 1.1 Pipeline

```text
Flow IR ──layout()──► Fixed IR ──► render / OFD write / PDF write
                          ▲
OFD / PDF read ───────────┘        DOCX read → Flow → layout
```

`ofdbox-folio-layout` exposes exactly one operation (`lib.rs:16`):
`layout(&FlowDocument, &mut dyn FontProvider) -> FixedDocument`. There is **no API to lay
text out inside an arbitrary rectangle**, and no consumer needs one today: DOCX text boxes
are unsupported (`docx/body.rs` handles `w:drawing` only as pictures, line 983 ff.), and
OFD/PDF reach Fixed IR by translating their own content streams.

### 1.2 Fixed IR surface (the render contract)

| Construct | Shape | Notes |
|---|---|---|
| `FixedDocument` | metadata, pages, shared `templates`, outline, attachments, `ResourceStore`, report, engine info | `fixed.rs:24-41` |
| `Page` | `PageInfo` + `Scene` + `TextLayer` + template layers + `LinkArea`s | `fixed.rs:60-71` |
| `Element` | only `Group`, `Path`, `Text`, `Image` | `fixed.rs:219-228` |
| `Group` | `Matrix` transform, optional `Clip`, `opacity`, `children` | `fixed.rs:178-187`; children order = paint order |
| `PathElement` | `Arc<Path>`, transform, fill, stroke, fill rule | `fixed.rs:232-243` |
| `TextElement` | font asset, size (mm), transform, `Arc<GlyphRun>`, fill, stroke | `fixed.rs:247-260` |
| `ImageElement` | image asset, `rect` in image space, transform, alpha | `fixed.rs:264-273` |
| `Paint` | `Color(Rgba)`, `LinearGradient`, `RadialGradient` | `paint.rs:191-200` |
| `StrokeStyle` | width, cap, join, dash array, dash offset, miter limit | `paint.rs:97-111` |
| `PathSegment` | MoveTo, LineTo, QuadTo, CubicTo, EllipseArc, Close | `path.rs:13-39` |
| `GlyphRun` | text, `Glyph { id, x, y, advance }`, `Cluster` mapping | `text.rs:31-85` |
| `TextLayer` | ordered `TextItem`s + `TextLine`s (selection/search/hit-test) | `text.rs:88-122` |
| `TemplateLayer` | shared `Scene` with `Background` / `Foreground` z-order | `fixed.rs:275-296` |
| `LinkArea` | rect + `LinkTarget::{Uri, Anchor}` | `fixed.rs:299-305` |

### 1.3 Renderer surface

`PreparedScene` commands are `PushLayer{clip,opacity}`, `PopLayer`, `FillPath`,
`StrokePath`, `DrawImage`, `DrawText` (`render/prepared.rs:29-93`). There is no command for
shadow, blur, glow, soft edge, blend mode, pattern fill or 3D — and no place in Fixed IR to
describe them either.

### 1.4 Text and font stack — the important limitation

Layout does not do shaping. It maps one character to one glyph through the font's `cmap`,
takes the advance from `hmtx`, and builds one `Cluster` per character
(`layout/engine/tables.rs:1818-1921`). There is no `rustybuzz` in the dependency tree
(it is only named in the "no dependency leaks" list of `docs/architecture.md`), so there is
no kerning, no ligature, no mark positioning, no bidi.

Also decisive for PPTX: **text without a font draws nothing.** A `TextElement` requires
`Arc<FontAsset>`; `TextStyle` only carries `family: FontFamily { name, fallback }`
(`flow.rs:490-507`). PowerPoint decks almost never embed fonts, so on any machine without
Calibri/等线 the text must degrade in a controlled way (see D8).

---

## 2. What PresentationML actually is

### 2.1 Part graph

```text
[Content_Types].xml
_rels/.rels
ppt/presentation.xml            sldIdLst, sldMasterIdLst, sldSz, notesSz, defaultTextStyle
ppt/_rels/presentation.xml.rels
ppt/slideMasters/slideMasterN.xml    cSld/spTree, clrMap, sldLayoutIdLst, txStyles
ppt/slideLayouts/slideLayoutN.xml    cSld/spTree, clrMapOvr, type
ppt/slides/slideN.xml                cSld/spTree, clrMapOvr, transition, timing
ppt/notesSlides/, ppt/notesMasters/
ppt/theme/themeN.xml                 clrScheme, fontScheme, fmtScheme, objectDefaults
ppt/media/*                          images, video, audio
ppt/charts/chartN.xml                (+ embedded xlsx)
ppt/diagrams/{data,layout,quickStyle,colors,drawing}N.xml
ppt/embeddings/*.bin                 OLE payloads
ppt/tableStyles.xml
```

Each part has its own `.rels`; relationships are how `p:pic`, hyperlinks, charts, media and
diagrams are resolved. Parsing is therefore "read rels, then follow ids", the same pattern
as the existing DOCX adapter (`docx/package.rs`).

### 2.2 The inheritance cascade (the defining feature of PPTX)

Unlike a page in OFD/PDF, a slide does not contain everything it shows. Four levels stack:

```text
theme (colors, fonts, fill/line/effect style lists, background fill styles)
  └ slide master  (cSld shape tree, clrMap, txStyles: title/body/other)
      └ slide layout (cSld shape tree, clrMapOvr, layout type)
          └ slide      (cSld shape tree, clrMapOvr)
```

Resolution rules that matter (ECMA-376 Part 1 §19.3 / §21.1; see the inheritance summary
in [the onedocument notes](https://recursiveai.org/onedocument/docs/presentations/) and the
[text-body spec digest](https://github.com/kaisery/ooxmlsdk/blob/f15b276c8d6ac55cd288d573de5395aab195a478/docs/specs/pml_text.md)):

- **Placeholder matching**: slide → layout by `p:ph/@idx` when non-zero (type-compatible
  first), else by type, `title` and `ctrTitle` matching each other; layout → master by role,
  where every content type and `subTitle` map to the master's body placeholder.
- **Text styles** for paragraph at level *n*, in order: shape `a:lstStyle` → layout
  placeholder `a:lstStyle` → master placeholder `a:lstStyle` → master `txStyles`
  (`titleStyle`/`bodyStyle`/`otherStyle` by role) → presentation `defaultTextStyle` →
  application defaults. Paragraph and run properties merge attribute by attribute; the
  bullet (none / character / auto-number / picture, with font, colour and size) is taken as
  a unit from the first source that names one.
- **Body properties and geometry** inherit the same way: insets, anchor, wrap, autofit
  kind, and — when the slide's shape has no `a:xfrm` at all — the shape's offset and extent.
- **Colour**: `p:clrMap` on the master, overridden by layout/slide `p:clrMapOvr`, maps
  `bg1/tx1/bg2/tx2/accent1..6/hlink/folHlink` onto theme `clrScheme` slots
  (`dk1/lt1/dk2/lt2/accent1..6/hlink/folHlink`), and the theme colour is then transformed
  by the requested `lumMod/lumOff/tint/shade/satMod/hueOff/alpha/...` list, in document
  order.
- **Shape styles**: `p:style` (`lnRef`, `fillRef`, `effectRef`, `fontRef` with `idx` and a
  colour) points into `fmtScheme` in the theme; `idx="0"` means "none". Most default
  PowerPoint autoshapes rely on this, so skipping it loses the accent-blue fill on every
  shape.
- **Background**: `p:bg` is either `p:bgPr` (solid/gradient/picture/pattern fill +
  effect list, optionally `shadeToTitle`) or `p:bgRef` (index into the theme's
  `bgFillStyleLst` + colour). Master → layout → slide, first one wins.

### 2.3 Geometry

- `a:xfrm` = `a:off` + `a:ext` (EMU), `rot` in 60000ths of a degree, `flipH`, `flipV`.
  Rotation is about the shape's **centre**.
- `a:prstGeom prst="..."` + `a:avLst` adjusting handles. ECMA-376 Part 1 §20.1.10 defines
  roughly 187 presets, each as a guide list over a normalised 0..100000 × 0..100000
  coordinate space using the `*/+-?:abs at2 cat2 cos max min mod pin sat2 sin sqrt tan`
  formula language, with fill modes (`norm`, `darken`, `darkenLess`, `lighten`,
  `lightenLess`) and optional stroke paths.
- `a:custGeom` = `pathLst` with `moveTo/lnTo/cubicBezTo/quadBezTo/arcTo/close`, each
  `a:path` carrying its own `w`/`h` and fill/stroke attribute.
- `p:grpSp` has two boxes: `off`/`ext` (the group on its parent) and `chOff`/`chExt` (the
  child coordinate space). Children are authored in `chOff..chExt` and mapped into
  `off..ext`; a group `rot` then rotates the whole group about its own centre.
- Connectors (`p:cxnSp`) plus `stCxn`/`endCxn` attachments — routing is application logic,
  but PowerPoint stores the resolved geometry in `a:xfrm` + `prstGeom` (`line`, `bentConnector3`,
  `curvedConnector3`, ...), so a reader can draw the stored result without re-routing.

### 2.4 Text

`a:txBody` = `a:bodyPr` + `a:lstStyle` + `a:p*` (order fixed, at least one `a:p`).
Per the [spec digest](https://github.com/kaisery/ooxmlsdk/blob/f15b276c8d6ac55cd288d573de5395aab195a478/docs/specs/pml_text.md):

- `a:bodyPr`: `lIns` 91440, `rIns` 91440, `tIns` 45720, `bIns` 45720 EMU;
  `wrap` (`square`|`none`); `anchor` (`t|ctr|b|just|dist`) + `anchorCtr`; `vert`
  (`horz|vert|vert270|eaVert|mongolianVert|wordArtVert|wordArtVertRtl`); `numCol`;
  `upright`; `compatLnSpc`; autofit choice `noAutofit | normAutofit | spAutoFit`.
- `a:normAutofit` may carry cached `fontScale` (1000 = 1 %) and `lnSpcReduction`; when the
  cache is absent the reader must shrink iteratively. `a:spAutoFit` means the **shape box
  grows** to fit the text, so the fill/outline rectangle depends on the text layout — layout
  must run before the shape is drawn.
- `a:pPr`: `marL`, `indent` (negative = hanging), `lvl` 0-8, `algn`
  (`l|ctr|r|just|justLow|dist|thaiDist`), `rtl`, `eaLnBrk`, `hangingPunct`, `defTabSz`,
  `a:lnSpc` (`spcPct` 100000 = 100 %, `spcPts` hundredths of a point), `spcBef`/`spcAft`,
  bullet group, `a:tabLst`, `a:defRPr`.
- `a:rPr`: `sz` hundredths of a point, `b`, `i`, `u` (18 underline styles), `strike`,
  `kern`, `spc` (tracking, hundredths of a point), `baseline` (thousandths of a percent),
  `cap`, `a:ln` (text outline), fill choice, `effectLst`, `a:highlight`, `a:latin/ea/cs/sym`
  (theme references `+mj-lt`, `+mn-ea`), `a:hlinkClick`.
- Bullet schemes: `a:buChar`, `a:buAutoNum` (dozens of numbering schemes incl. roman,
  alpha, circled, CJK), `a:buBlip`, `a:buFont`, `a:buClr`, `a:buSzPct`/`buSzPts`.

### 2.5 Tables, charts, diagrams, media

- `p:graphicFrame` wraps `a:graphic`/`a:graphicData`: a table (`a:tbl`), a chart
  (`c:chart`), a diagram (`dgm:relIds`), an OLE object (`p:oleObj`), or a video/audio
  (`p:pic` + `a:videoFile`/`a:audioFile`).
- Table: `a:tblGrid/a:gridCol@w` (scaled if the sum differs from the frame's `ext`),
  `a:tr@h` as a **minimum**; cells own a `txBody`, `tcPr` (per-side `lnL/lnR/lnT/lnB`,
  margins, `a:cell3D`), merges via `gridSpan`/`rowSpan`/`hMerge`/`vMerge`; the table style
  (`tblStyleId` → `tableStyles.xml`) supplies the borders PowerPoint shows.
- SmartArt: `dgm:relIds` → `data`, `layout`, `quickStyle`, `colors`, plus (from modern
  PowerPoint) a cached `drawing#.xml` that holds an already-laid-out shape tree. The
  [SmartArt briefing](https://github.com/SteveGJones/jack-tar-deckhand/blob/main/research/report-1-landscape-and-spec.md)
  describes this split: the drawing part is a fallback render, editability lives in
  data + layout.
- Animation and transition: `p:timing` (behaviour trees) and `p:transition`. Nothing in
  Fixed IR or the reader models time.

---

## 3. Fit matrix

Verdict legend: **fits** = adapter-only work; **fits with work** = needs a new helper or a
bounded extension; **missing** = the IR cannot express it; **out** = deliberately ignored.

| PPTX concept | Nearest IR construct | Verdict |
|---|---|---|
| slide | `Page` (uniform `PageInfo` size) | fits |
| slide size / `p:sldSz` | `PageInfo.media_box`/`crop_box` (mm) | fits |
| shape tree order | `Group.children` order | fits |
| `p:grpSp` + `chOff/chExt` | `Group.transform` (scale + translate) | fits |
| `a:xfrm` `rot`/`flipH`/`flipV` | `Matrix` baked per element | fits |
| solid fill + colour alpha | `Paint::Color(Rgba)` | fits |
| gradient fill (`lin`/`path`) | `Paint::{LinearGradient, RadialGradient}` | fits (angle → endpoints, path → radial) |
| pattern fill | none | missing (fallback: `fgClr` solid + diagnostic) |
| picture fill (`a:blipFill`) | `Group{clip: shape path}` + `ImageElement` | fits with work |
| picture crop `a:srcRect` | `ImageElement.rect` (image space) | fits |
| duotone / `biLevel` / `alphaModFix` | none (no pixel post-processing hook) | missing (diagnostic) |
| line width/cap/join/dash/miter | `StrokeStyle` | fits |
| compound line, line alignment (`cmpd`, `algn="in/ctr"`) | none | missing (approximate) |
| shadow / glow / soft edge / reflection / 3D | none anywhere | missing |
| preset geometry (≈187) | `Path` from the adapter | fits with work (geometry engine) |
| custom geometry + guides | `Path` (`MoveTo/LineTo/Quad/Cubic/ArcTo`) | fits (needs guide formula evaluator) |
| text run, fonts, size, colour | `TextElement` + `GlyphRun` | fits |
| text fill/stroke | `TextElement.fill` + `stroke` | fits |
| letter spacing `spc` | bake into glyph advances | fits with work |
| underline / strike / highlight | adapter draws paths and rects | fits with work |
| superscript/subscript | baseline shift into glyph `y` | fits |
| small caps `cap` | uppercase the text (text layer loses the original) | fits with work |
| vertical text (`vert`, `eaVert`) | per-line rotated `transform` | fits with work (CJK upright runs degrade) |
| text warp `prstTxWarp` | none | out |
| bullet char / auto-number | adapter emits the marker as a run | fits with work |
| autofit (`normAutofit`/`spAutoFit`) | adapter-side layout loop | fits with work |
| table | no table element: flatten to paths + text | missing element |
| chart | none | out (placeholder + diagnostic) |
| SmartArt | cached drawing part → shapes | fits with work |
| OLE object | `p:oleObj` preview blip → `ImageElement` | fits with work |
| audio/video | poster frame + diagnostic | out |
| shape hyperlink | `LinkArea` | fits |
| slide-jump hyperlink (`ppaction://hlinksldjump`) | `LinkTarget` has only `Uri`/`Anchor` | missing |
| master/layout background | `TemplateLayer{Background}` | fits with work |
| placeholder-inherited content | must be *expanded* per slide (no inheritance in Fixed IR) | fits (adapter resolves first) |
| notes page | none | out |
| animation/transition | none | out |

---

## 4. Difficulties, ranked

Ordered by "how much it blocks a usable reader", not by how interesting it is. Sizes are
estimates for one engineer comfortable with the codebase.

### D1. Text in a box: the single largest subsystem (XL)

Every visible string on a slide is text inside a shape. To turn it into `TextElement`s you
need: usable rect = `ext` − insets; per-level indent and hanging indent; bullet marker
laying out *before* the text; measuring with our font stack; line breaking (rules already
exist in `layout/engine/linebreak.rs` but are `pub(crate)`); alignment (including `dist`);
line spacing where 100 % means the font's line height (our `FontData::line_height()` matches
that definition, `layout/engine/font.rs:82-84`); space before/after; vertical anchor;
autofit; then glyph positions and a `TextLayer` with reading order.

Why it is hard: it is a second layout engine (box-constrained, non-paginating) next to the
existing page engine, and it interacts with everything else (autofit changes the shape box,
which changes the fill; bullets change indents; vertical text changes the transform).
It is also where our font stack's limits bite: no shaping means no kerning and no ligatures,
so line breaks will differ from PowerPoint's on tight text. That is acceptable only if it is
documented, like DOCX's "approximates Word" caveat.

Mitigation: build it once as a reusable helper (a `text_box` API in `ofdbox-folio-layout`, or
a module in the new crate that reuses `linebreak` and `FontStore` via a small public
surface). It is exactly what DOCX text boxes need too, so it pays for itself.

### D2. The inheritance cascade (L, but mechanical and test-heavy)

Everything on a slide is the result of four levels plus a theme. Getting this wrong is not
"a missing feature", it is "the whole deck is the wrong colour and the title is at the wrong
place". The work itself is unglamorous XML plumbing: rels, `clrMap`, `txStyles`, `fmtScheme`,
`p:style` refs, `defaultTextStyle`, background resolution, placeholder matching by
`idx`/type, per-attribute merging.

Mitigation: model it as an explicit "resolved shape" pass (resolve → then translate to Fixed
IR), and unit-test the resolver against hand-written minimal decks rather than screenshots.

### D3. Preset geometry and the guide formula language (L)

Without an engine, `roundRect`, `ellipse`, `arrow`, `callout`, `star`, `chevron` all collapse
to rectangles, which is visibly wrong for a deck. With an engine you need the preset table
(≈187 shapes, each a list of guides and paths), the formula evaluator, adjustment handles,
and the `darken/lighten` fill modes.

Mitigation: generate the table from the normative `presetShapeDefinitions.xml` at build time
into Rust data, or hand-write the top ~25 presets and degrade the rest to their bounding
rectangle with a diagnostic. Start with the top 25; the long tail is rarely load-bearing.
Custom geometry (`custGeom`) shares the evaluator and is cheaper.

### D4. Paint and effects beyond the IR (M/L, and an IR decision)

`Paint` covers solid, linear and radial gradient only. PPTX adds pattern fills, picture
fills (approximable by clipped groups), theme-colour transform chains (adapter-local, fine)
and — the real gap — **effects**: outer/inner shadow, glow, soft edge, reflection, 3D.
There is no `Element` field and no `RenderCommand` for them.

Mitigation: phase it. P1 drops effects with a diagnostic. P2 adds one IR capability
(`Element`-level effect list, initially outer shadow only) plus one prepared-scene primitive,
in line with `docs/development-plan.md` Phase 4's rule that each capability gets exactly one
IR representation and one scene primitive.

### D5. Tables (M)

PPT tables are fixed-geometry grids with per-side borders, cell margins, merges, a table
style, and rows that grow (a row's `h` is a minimum; content can push the table past the
frame). Fixed IR has no table element, so the choice is flatten-to-paths-and-text (loses
nothing visually, and cell text needs D1 anyway) or add a table element (renderer + OFD/PDF
writer burden). Flattening is the right first move; note that a grown table changes its
own geometry, so it must be laid out before drawing.

### D6. Charts, SmartArt, OLE, media (chart = XL, rest = S/M)

Charts are a rendering project of their own (axes, series types, layout, fonts, embedded
workbooks). SmartArt is cheap if you read the cached `drawing#.xml` shape tree; expensive if
you implement the layout algorithms. OLE has a preview blip; media has a poster frame.

Mitigation: define the degradation policy once (placeholder frame + diagnostic per object
type) and implement the cheap wins (SmartArt drawing part, OLE preview) in P2.

### D7. Architectural: Fixed IR is a render model, not a deck model (decision)

Fixed IR has no shape ids, names, placeholder roles or inheritance links by design
(`docs/architecture.md` contract 1 and 2). So A (render) is natural, but B (round-trip edit)
is not: editing needs the resolved-but-unflattened picture, and re-saving needs
untouched-part preservation. The current DOCX adapter made the opposite choice — keep the
flow model, flatten styles — and that works because DOCX *is* a flow format. A deck is not.

Consequence: if "open a deck, tweak a title, save" is ever a requirement, a third model
(presentation: slides, shapes, placeholders, geometry) is needed, and PPTX read should target
that model *and* derive Fixed IR from it, so the two never drift. Deciding this now is
cheap; deciding it after the adapter is written is not.

### D8. Fonts are missing by default (product-level, S in code, big in UX)

A `TextElement` without a `FontAsset` cannot be drawn, and the current layout path drops the
piece entirely when no font resolves (`layout/engine/tables.rs:1818-1841` returns `None`),
which would also drop it from the text layer — that is worse than OFD's documented behaviour
("text kept in the text layer but not drawn"). Decks referencing Calibri/等线 are the norm,
so this is not an edge case.

Mitigation: make the adapter emit `TextItem`s with a synthetic empty `FontAsset` and *no*
scene element when no font is available, so selection/copy/search still work; optionally
bundle one small open-licensed Latin fallback and document a CJK fallback story. This is a
product decision, not just code.

### D9. Units, coordinates and degenerate geometry (S, but pervasive)

EMU is an integer unit: 1 mm = 36000 EMU, 1 pt = 12700 EMU, `rot` is 60000ths of a degree,
`ST_Percentage` is 1000ths of a percent, `srcRect` is 1000ths of a percent. Shapes can be
off-slide, negative, zero-sized, or inside groups with `chExt` of zero. Every such case must
be clamped or skipped with a diagnostic, never panic (contract 6).

### D10. Reader integration (M)

`DocumentSource` fits slides well (`source.rs:117-137`): page count from `sldIdLst`,
`page_info` from `p:sldSz`, `load_page` parses one slide part. Shared master/layout/theme
must be parsed once at open and kept in the source. Two things need decisions rather than
code: **text reading order** (z-order is PowerPoint's own reading order, but is not
top-to-bottom; pick one and document it) and **outline** (PPT has none — synthesise from
`title`/`ctrTitle` placeholder text, with `Destination { page, point }`). Cache accounting is
fine: `Page::estimated_bytes` already counts template layers (`fixed.rs:105-115`).

### D11. Robustness, limits and determinism (S/M, non-negotiable)

Zip bombs and duplicate entry names, deep XML nesting, cyclic rels, `mc:AlternateContent`
(pick `Choice`, never both `Choice` and `Fallback` — drawing both is a classic bug), huge
`avLst`/guide lists, 100k slides. `Limits` (`source.rs:44-68`) already has the fields; they
must be threaded through. Determinism: no clock, no `HashMap` iteration order, and autofit
must iterate a bounded number of times so the same file always renders identically.

### D12. No test corpus (S, but blocks everything)

The workspace sample library has 1136 PDFs, 16 DOCX, 3 ODT and **zero PPTX** files. Without
fixtures there is no way to tell "wrong" from "unimplemented", and no golden-image gate like
the one `docs/development-plan.md` Phase 5 asks for. Fixtures can be generated (the
`office-pptx` skill, `python-pptx`, LibreOffice) and must cover: theme-colour shapes,
placeholders with inherited text styles, autofit text, groups, tables, image crop, SmartArt
cached drawing, and one deck per vertical-text case.

---

## 5. Architecture options

**Option A — PPTX as another Fixed-IR front end (recommended now).**

```text
ofdbox-folio-pptx:  package/rels → resolve(master,layout,theme,clrMap,txStyles)
                    → per-slide translate (shapes, text, tables) → Fixed IR
```

Mirrors `ofdbox-folio-ofd`/`-pdf` exactly, so the reader, cache, selection, search, renderer,
OFD/PDF writers and the whole verification culture apply unchanged. Cost is concentrated in
D1-D3, all inside one new crate plus one shared text-box helper.

**Option B — add a presentation model to `ofdbox-folio-ir`.**

`ir::presentation::{Presentation, Slide, Shape, Placeholder, Geometry}`, then
`Present → Fixed` as the one-way layout. Buys round-trip editing, notes, animations later.
Doubles the IR surface and needs its own contract document. Worth it only if editing is a
product goal.

**Option C — author decks from Flow IR.**

`Flow IR → slides` where a heading starts a slide, body blocks fill the body placeholder,
images become pictures, tables become PPT tables, then write `.pptx`. This is the path that
makes "Word/PDF/Markdown → deck" possible, and it reuses D1 (text in a placeholder) directly.
Independent of A, and small once D1 exists.

Recommendation: do **A**, build D1 as a shared helper, then **C**; keep **B** as a documented
door, not a first step. Do not bend Flow IR with coordinates — that breaks contract 4 in
`docs/architecture.md` and every DOCX writer test.

---

## 6. Phased plan (for discussion)

| Phase | Content | Acceptance |
|---|---|---|
| P0 | crate skeleton, `probe()`, package/rels reader, limits, slide list, `p:sldSz` → `PageInfo`, empty-page-per-slide | `Document::open_bytes` returns a reader with correct page count and sizes; damaged slide → placeholder + diagnostic |
| P1 | theme + `clrMap` + `p:style` colour resolution; shape tree; rect/roundRect/ellipse/line/custom geometry; solid/gradient fills; strokes; pictures (crop, stretch); groups; z-order | a flat deck of autoshapes and pictures renders recognisably; golden images for 8-10 fixtures |
| P2 | D1 text in a box: paragraphs, runs, levels, bullets, anchor, insets, wrap, autofit, underline/strike/highlight, letter spacing; `TextLayer` + selection | text decks render, select, copy and search correctly; missing-font decks stay searchable |
| P3 | preset geometry engine; tables flattened; SmartArt cached drawing; OLE preview; masters as template layers | real-world decks from the corpus match visually except known diagnostics |
| P4 | effects (outer shadow first, IR + prepared scene), pattern fill, vertical text polish | effect fixtures; `RenderCommand` capability list updated |
| writer | Fixed IR → PPTX (shapes as freeforms/text boxes/pictures); later Flow → slides | written deck opens in PowerPoint, round-trips through our reader |

---

## 7. Decisions needed before code

1. **Scope of "support"**: read/render only (A), or is round-trip editing (B) a product goal?
2. **Deck authoring** (C): is "document → deck" in scope now, or later?
3. **Text fidelity policy**: accept our own line breaking (documented deviation) or invest in
   shaping (`rustybuzz`) first? Shaping would improve DOCX output too, but is a separate
   project with a determinism and MSRV cost.
4. **Font strategy**: bundle a fallback font (which licences), or require a `FontProvider`
   like OFD does today?
5. **Effects**: drop with diagnostics in P1 (fast) or add one IR effect now (slower, better
   fidelity on themed decks)?
6. **Charts/SmartArt**: placeholder-only, or invest in the cached-drawing path?
7. **Where the text-box layout lives**: `ofdbox-folio-layout` (shared, needs a new public
   API) or the PPTX crate (private, duplicated later by DOCX text boxes)?

---

## Appendix A — unit conversions

| PPTX | Unit | To Fixed IR / Flow IR |
|---|---|---|
| `a:off`, `a:ext`, insets, `marL` | EMU (1 in = 914400) | mm = emu / 36000 (exact) |
| `a:rPr@sz` | hundredths of a point | mm = sz * 127 / 36000 |
| `spcPts@val` | hundredths of a point | mm = val * 127 / 36000 |
| `spcPct@val` | 1000ths of a percent | multiplier = val / 100000 |
| `a:xfrm@rot` | 60000ths of a degree | radians = rot / 60000 * π / 180 |
| `fontScale`, `lnSpcReduction` | 1000ths of a percent | multiplier |
| `baseline` | 1000ths of a percent | offset = pct / 100000 * line height |
| `a:srcRect` | 1000ths of a percent | fraction of the image rect |
| `a:ln@w` | EMU | mm = w / 36000 |

Default slide sizes: 16:9 `12192000 × 6858000` EMU = 338.667 × 190.5 mm;
4:3 `9144000 × 6858000` EMU = 254 × 190.5 mm.

## Appendix B — XML → Fixed IR cheat sheet (P1 slice)

```text
p:sldSz                      → PageInfo.media_box/crop_box + Scene.size
p:sp   (no ph)               → Element::Group(local) or PathElement/TextElement
p:sp   (ph)                  → same, after resolving layout/master inheritance
p:grpSp                      → Group{transform: chOff/chExt → off/ext}
p:pic                        → Element::Image (crop from a:srcRect, alpha from a:alphaModFix)
p:cxnSp                      → PathElement (stroke only)
p:graphicFrame/a:tbl         → grid lines as PathElements + cell text (P3)
p:graphicFrame/c:chart       → placeholder rect + Diagnostic(UnsupportedObject)
p:graphicFrame/dgm:relIds    → cached drawing shapes (P3) else placeholder
p:sp/a:txBody                → TextElements + TextItems (P2)
p:bg / p:bgPr / p:bgRef      → background PathElement in the root group
p:hlinkClick                 → LinkArea (Uri) / gap for slide jumps
```
