# EMF and EMF+ Fidelity Plan

This document is the working plan for remaining metafile fidelity work.
It intentionally prioritizes correctness over visual polish.

## Decision rule

Work is ordered by the user-visible consequence of leaving it unfinished:

1. **P0 — content loss or whole-picture failure.** A feature that can make
   text or an entire EMF+ picture disappear, or can turn a mixed EMF/EMF+
   drawing into the wrong fallback, comes first.
2. **P1 — clearly wrong structure, visibility, geometry or clipping.** The
   content is present, but it is clipped incorrectly, positioned incorrectly
   or drawn with the wrong geometry.
3. **P2 — visual mismatch with the content present.** For example an
   approximate hatch pattern, a texture detail, or a duplicated translucent
   fill.
4. **P3 — optional decoration.** Shadows, glows, reflections, soft edges,
   pattern fills, table-style decoration and similar effects. A missing
   shadow leaves the content correct, so these do not block correctness work.

A feature only moves up this list when a real sample or a concrete diagnostic
shows that it is needed. Adding coverage merely because a specification has a
field is not a sufficient reason.

## Current baseline

- Final deliverable baseline: `main` at
  `fb6099f00596584f097f3d3eeb7521ac7470b7ae`; the package was refreshed on
  2026-12-21 and the final 13-deck conversion at this baseline reproduced the
  published OFDs.
- Sample corpus: 13 presentations containing 39 EMF and 20 WMF media files.
- Reference comparisons are made with
  `scripts/pptx-compare.ps1`; HOU4 page 2 and VI5M page 26 are the current
  EMF-focused regression pages.
- Current known EMF-focused MAE baselines:
  - HOU4 page 2: about 8.38
  - VI5M page 26: about 4.01
- Many recent EMF+ readers have synthetic fixtures but no matching record in
  the current sample corpus. They must not be treated as sample-validated until
  a real page exercises them.
- VI5M image19 combines EMF+ with legacy `GetDC` fallback and texture-brush
  data. Its texture brush deliberately stays on the legacy path so that the
  output keeps matching PowerPoint's legacy marker drawing.

## Real-sample diagnostics inventory

The inventory was run on 2026-12-20 over the 13 deliverable decks using
`dump` with diagnostic output enabled. The corpus contains 39 EMF and 20 WMF
media files; five decks contain EMF media and three of those also contain WMF
media.

### Results

| Area | Result |
| --- | --- |
| EMF+ whole-stream fallback | 38 of 39 EMFs play natively; only VI5M image19 reports `emf_plus_fallback=true`, and it still produces 1,346 items from its legacy application records |
| EMF+ skipped records | Empty map for all 39 EMFs |
| Legacy skipped records | 3 in HOU4 image1 and 3 in VI5M image37; all six are zero-count or zero-offset `ExtTextOut` records, so no text content is lost |
| Legacy glyph-index text | No `ETO_GLYPH_INDEX` hit in the corpus (ExtTextOut/PolyTextOut/SmallTextOut) |
| Legacy clipping records | 1,065 `ExtSelectClipRgn` records in 30 EMFs, all `RGN_COPY` (980 one-rectangle regions, 85 zero-size resets); 261 `SelectClipPath` records in 4 EMFs, all `RGN_AND` |
| EMF+ DrawDriverString | 170 Unicode records; no glyph-index record hit |
| EMF+ DrawString | No record hit in the current EMF set |
| EMF+ containers | No BeginContainer/EndContainer record hit |
| Texture brushes | 242 texture-brush object records are present; the one forced fallback (VI5M image19) still renders content through its legacy records |
| WMF | All 20 files parse; three files (GMK image6, IXZ image6, VRX image32) contain `SetMapMode(MM_ANISOTROPIC)` records, now recognised without a skip; no other WMF records are skipped |

The inventory found one real P0 crash in the deliverable corpus: GMK image18
contained a path with more than 4,096 decoded points and panicked in
`parse_path` because the point buffer was capped while the type-array index was
not. This change removes the cap after the existing size validation, adds a
5,000-point path fixture, and the file now reads benignly with one item.

The absence of a blank-picture hit or glyph-index hit in the current 13 decks
does not remove P0.1/P0.2 from the plan: they remain latent content-loss risks
for future decks. It does mean that further broad spec coverage should not be
driven by assumptions beyond this corpus.

## P0 — content loss or whole-picture failure

### P0.1 — Audit whole-stream EMF+ fallback

The reader currently rejects a stream in `EmfPlus::supported` when a feature is
outside the native set. Some unsupported records or object variants, including
container records and some texture-brush variants, can therefore force the
entire EMF+ stream onto the legacy interpreter. A pure EMF+ picture with no
legacy fallback drawing can become empty or lose most of its content.

The goal is containment, not necessarily full specification coverage:

- an unsupported object or state record must not invalidate unrelated draw
  records by default;
- a per-object or per-record degradation must preserve the rest of the native
  EMF+ stream where possible;
- any remaining whole-stream fallback must be diagnosed and covered by a
  fixture;
- `BeginContainer`, `BeginContainerNoParams` and `EndContainer` need a native
  state implementation or an explicit, safe degradation;
- transformed texture, `BrushDataDoNotTransform`, Clamp wrapping and non-bitmap
  textures need either native handling or a per-brush fallback that keeps the
  other EMF+ records.

Status: implemented. A pure EMF+ stream now plays natively even when an
individual record or object is unsupported, and the unsupported record is
reported once in `emf_plus_skipped_records`. A stream with `GetDC` fallback or
legacy drawing records still keeps the legacy-compatible whole-stream fallback
when the EMF+ stream has unsupported features. Container records currently use
the explicit per-record skip path rather than implementing their state.

Acceptance:

- a fixture with a supported draw followed by an unsupported object/state
  record still emits the supported draw;
- a pure EMF+ fixture does not silently become an empty picture because of a
  single unsupported feature;
- existing mixed-EMF+ `GetDC` compatibility, including VI5M image19, does not
  regress.

### P0.2 — Diagnose glyph-index text instead of dropping it silently

Currently two text paths can silently drop text:

- legacy `ETO_GLYPH_INDEX` in `ExtTextOut`, `PolyTextOut` and `SmallTextOut`;
- EMF+ `DrawDriverString` when its glyph-index mode is used.

A glyph-index string needs a font-mapping path, a safe fallback, or an explicit
diagnostic instead of an empty string. Missing text is a content failure, not
a typographic approximation.

Status: explicit diagnostics implemented. Legacy `ETO_GLYPH_INDEX` and EMF+
`DrawDriverString` glyph-index mode increment
`PictureDiagnostics::glyph_index_text`; the EMF+ path also records 0x4036 in
`emf_plus_skipped_records`. The characters are still not recovered because the
metafile reader has no font cmap or font provider access while parsing; actual
glyph recovery needs a font-aware reader/renderer path and remains tracked.

Acceptance:

- glyph-index fixtures produce either the mapped text or a visible diagnostic
  and do not silently return no drawing;
- UTF-16 text paths keep their current output.

### P0.3 — Run a real-sample diagnostics inventory

Before adding more specification coverage, inventory the actual corpus:

- which EMFs trigger whole-stream fallback;
- which fallback record kinds occur and how often;
- which EMF+ records are skipped;
- whether any pure EMF+ file becomes blank after fallback;
- whether glyph-index text appears;
- which pages rely on the legacy fallback alone.

The resulting table should drive the next work items. Do not expand generic
legacy or EMF+ coverage without a hit in this inventory or a specific
correctness fixture.

Acceptance:

- the inventory is recorded in this document or a linked report;
- each P0/P1/P2 candidate has a sample hit, a concrete correctness reason, or a
  clear "backlog only" status.

### P0.4 — Refresh final deliverables and regression baselines

After the priority work:

- regenerate the 13 OFD files, CSV and zip under
  `D:\OFDBox-Workspace\OFD文件\pptx\`;
- verify OFD readability;
- render OFD to PNG and PDF;
- rerun the PowerPoint comparisons and record the HOU4/VI5M metrics;
- report any changed page and the reason for the change.

This is a release gate, not an optional polish task.

Status: refreshed and validated on 2026-12-21 from `main`
`fb6099f00596584f097f3d3eeb7521ac7470b7ae`. The P2/P3 work had already
reproduced the `60b8618` package byte-identically; after the section-3 chart,
preset and OFD changes the final 13-deck conversion reproduced the published
package again, with only GMK changed by the new preset geometry support.

- 13 OFD files, the CSV and the 14-entry zip were published under
  `D:\OFDBox-Workspace\OFD文件\`. The CSV was regenerated with all four columns
  intact after the previous publish step produced empty rows.
- HOU4 and VI5M were reconverted, both OFDs opened for PDF conversion with
  matching page counts (12 and 41), and all 53 pages rendered to PNG without
  error. The other eleven OFDs are byte-identical to the previous validated
  package, whose 309-page render and PDF checks still apply.
- All 13 decks were diffed against the Office reference renders. HOU4 page 2
  MAE is 8.38 (was 8.40), VI5M page 2 is 18.05, page 11 is 4.29 (was 4.31),
  page 18 is 4.61 (was 4.62), and page 26 is 4.01.
- Compared with the previous package, HOU4 and VI5M changed in size
  (2,177,546 -> 2,177,471; 3,285,802 -> 3,285,635 bytes); the other eleven
  OFDs are byte-identical. HOU4 page 2 changes are the LightDownward/Upward
  hatch spacing and VI5M changes are the P2 EMF+ hatch/cap playback refinements.
  The unchanged pages retain the previous metrics and the changed pages are
  still dominated by the pre-existing EMF+ gaps documented below.
- The final section-3 refresh changes only GMK (5,190,852 -> 5,191,103 bytes);
  its diagram pages 38 and 39 improve from MAE 10.44 to 9.69 and 9.21 to 8.46
  with the ECMA preset geometry table, while pages 37, 40 and 41 keep their
  metrics. GMK was converted to PDF successfully; the other twelve OFDs remain
  byte-identical.

## P1 — clearly wrong structure, clipping or geometry

### P1.1 — Complete clipping correctness

Remaining gaps:

- `SetClipRegion` complex Region trees in EMF+;
- legacy `SelectClipPath` OR/XOR combined with an existing clip;
- `EMR_EXTSELECTCLIPRGN`;
- explicit interaction between complex EMF+ clips and mixed legacy `GetDC`
  drawing.

Do these when the diagnostics inventory shows a hit or when a fixture proves
that content is being hidden or exposed incorrectly.

Status: EMF+ `SetClipRegion` now accepts complex boolean region trees and
combines them with the existing clip terms; legacy `ExtSelectClipRgn` decodes
RegionData rectangle lists and supports COPY, AND and DIFF (and OR/XOR when no
clip is active), and `SelectClipPath` OR without an existing clip is a no-op.
Legacy `SelectClipPath` OR/XOR over an existing clip remains skipped. This is a
real-sample item: all 1,065 observed `ExtSelectClipRgn` records are `RGN_COPY`,
and all observed `SelectClipPath` records are `RGN_AND`. The skipped OR/XOR
combinations have no hit in the deliverable corpus and stay explicit backlog.

### P1.2 — Resolve legacy pen width scaling

A previous width-scaling correction improved HOU4 but regressed VI5M, so it was
reverted. The current line width can be mathematically inaccurate. Resolve it
with a case-by-case investigation of transform, device scale and the reference
renders; do not reapply the old one-line change.

Status: P1 scope closed. The renderer already applies the shape transform scale
to stroke widths, so passing a mapping-scaled legacy pen width to `stroke_of`
was a real double scale. A global logical-width change on current main gave
HOU4 page 2 MAE 10.37 -> 9.47 but VI5M page 26 MAE 4.01 -> 6.80 and was
rejected. Class-by-class analysis showed that the affected HOU4 lines use
cosmetic pens (without `PS_GEOMETRIC`): their pen-width unit is fixed and must
not be multiplied by the mapping scale. Applying the logical width only to
cosmetic pens gives the same HOU4 improvement (9.47) while leaving VI5M at 4.01;
that class is implemented. The geometric `ExtCreatePen` widths in VI5M image19
were re-tested and the existing behavior matches the reference better than the
unscaled alternative, so no replacement rule is justified by the corpus.
Geometric width classification is moved to the P2 follow-up below; keep the
current behavior until a fixture shows a better class rule.

### P1.3 — Content-missing drawing records

`0x4037 StrokeFillPath` is currently skipped. Promote it to P1 if the
diagnostics inventory finds it; otherwise keep it in the backlog. Apply the same
rule to any other skipped record that represents a whole shape or text rather
than a setting.

## P2 — visual approximation with content present

- `DrawString` advanced StringFormat flags beyond the implemented
  trimming/tracking/leading-and-trailing-margin/tab-stop support (the GDI+
  fit, digit-substitution and hotkey interactions remain);
- RTL and vertical text when a real sample needs it (EMF+ `DrawString`
  direction flags now reverse horizontal runs and rotate the vertical layout;
  full bidi shaping and vertical East Asian layout remain font-engine work);
- translucent overlap in union/XOR/complement clip terms and boolean Region
  fills (disjunctive terms are now split into pairwise disjoint terms; the
  previous overlapping replay remains the capped fallback when the 256-term
  budget is exceeded);
- transformed texture, Clamp texture and non-bitmap texture details once
  whole-stream fallback containment is complete (transform matrices,
  DoNotTransform, bitmap/embedded-metafile tiling and WrapMode 4 are now
  parsed; Clamp is approximated with a single texture placement);
- EMF+ custom start/end caps (default and adjustable-arrow
  cap data, fill and outline paths, start and end caps, and the stroked
  `DrawPath`/`DrawLines`/`DrawArc`/`DrawCurve`/`DrawBeziers` primitives are now
  emitted; closed primitives do not receive caps);
- exact complex hatch patterns (LightDownward/UpwardDiagonal spacing, the
  dashed diagonal/horizontal/vertical styles, Divot, DottedGrid and
  DottedDiamond now follow their own definitions; the remaining decorative
  checkerboard, brick, weave and outlined/solid diamond approximations are
  tracked under P3.7);
- remaining legacy/WMF coverage not represented in the sample inventory
  (`SetMapMode` MM_TEXT, MM_LOMETRIC, MM_HIMETRIC, MM_LOENGLISH,
  MM_HIENGLISH, MM_TWIPS, MM_ISOTROPIC and MM_ANISOTROPIC are now reproduced;
  `SetViewportExt`/`SetViewportOrg`, offset origins and scale-extent records are
  handled, with unknown modes still explicit skips);
- geometric `ExtCreatePen` width classification and any per-width scaling rule
  (classification is centralized in `pen_width_scale`: geometric pens follow the
  world/mapping scale, cosmetic pens keep their fixed unit; the sample corpus
  gives no evidence for a width threshold, so the uniform rule is retained and
  regression-tested);
- font-aware recovery of glyph-index text (`read_with_glyphs` and the
  `GlyphTextSource` reverse-cmap hook now recover legacy `ETO_GLYPH_INDEX`
  text, `EMR_SMALLTEXTOUT` glyph text and EMF+ `DrawDriverString` glyph runs;
  callers without a font source and unresolvable glyphs still keep the
  `glyph_index_text` diagnostic, and the corpus currently has no glyph-index
  hit).

These items should be scheduled only when they produce a real visual regression
or when the remaining implementation is small and well isolated.

## P3 — decoration and deferred coverage

Do not prioritize these ahead of P0 or P1:

- inner shadows, glows, reflections and soft edges (now approximated as extra
  composed layers: an offset inner-shadow crescent plus clipped inner-edge
  stroke layers for blur, soft-edge stroke rings, glow stroke/shadow and
  flipped reflection; blur falloff and gradients remain approximations; a
  zero-offset inner shadow without blur is left undrawn because the clipped
  overlay darkened the sample fill, and soft edges are suppressed when the same
  shape also has an outer shadow because the combined ring approximation
  regressed the diagram sample);
- pattern fills and remaining text effects (known pattern presets are expanded
  into clipped tiled vector geometry with simplified density/confetti motifs
  and a blended-solid fallback; text glow is approximated by a zero-offset
  outer shadow and text reflection by mirrored fade bands while text inner
  shadows and soft edges remain diagnostics);
- table-style decoration (the built-in Medium Style 2 Accent 1 is applied from
  the table flags; unknown styles with header/banding flags now use the same
  theme-accent approximation instead of a plain grid, with other style
  definitions still approximated);
- tiny-skia outer-shadow support (path, stroke, text and image shadows render in
  the tiny-skia backend with a separable Gaussian blur matching the GPU radius
  and sampling step);
- GPU/CPU visual parity, now covered by GPU compositing and regression tests for
  shadows, blend modes, isolated layers, soft masks, knockout groups, tiling and
  nested clips;
- rare legacy/WMF records and advanced StringFormat decoration flags (WMF
  `TextOut`/`ExtTextOut` with glyph-source recovery, `Arc`/`Pie`/`Chord` are
  now drawn; DrawString clipping now separates `NoClip`/`FitBlackBox` from
  `NoWrap`/`LineLimit`; remaining exotic legacy records stay explicit skips);
- cosmetic hatch-pattern refinements (Small/LargeCheckerBoard and SolidDiamond
  now use filled tiles instead of stroked approximations; diagonal brick,
  weave, plaid and sphere patterns remain approximations);

## Out-of-scope content gaps (now addressed)

The following were outside the EMF/EMF+ implementation checklist, but they
were content-visible gaps in the wider presentation reader. All four are now
covered:

- bubble, radar, area, stock, surface and pie-of-pie charts are now drawn
  (3-D variants are flat, stock charts draw series lines with high-low ranges,
  surface charts draw a colour grid, and pie-of-pie charts draw two side pies);
- preset geometries are evaluated from the compact outlines or the ECMA-376
  DrawingML definition table (including `corner`, `halfFrame` and
  `circularArrow`); only names absent from both still fall back to a bounding
  box;
- OFD pattern and mesh fills are now preserved by the reader as native fill
  metadata and written back by the OFD writer, with the vector approximation
  retained for renderers;
- PDF mesh shadings (types 4-7) are read, sampled into images for rendering, and keep up to
  1,048,576 triangles (the extraction cap) as explicit-triangle `NativeFill::Mesh` metadata for PDF writeback;

## Definition of done for each item

- one focused branch and PR from `origin/main`;
- focused fixture coverage plus regression tests;
- README or plan documentation updated when behavior or limits change;
- `cargo fmt --all -- --check`;
- `cargo clippy --workspace --all-targets --locked -- -D warnings`;
- `cargo test --workspace --locked -j 1`;
- `cargo doc --workspace --no-deps --locked`;
- CI `CI required` green, then squash merge and report the merge commit.

## Status

- [x] Prioritized plan documented.
- [x] Real-sample diagnostics inventory recorded.
- [x] Whole-stream EMF+ fallback containment implemented.
- [x] Glyph-index text paths diagnosed instead of silent; a caller font/cmap
      now recovers legacy and EMF+ glyph-index text.
- [x] Clipping correctness resolved for observed sample hits; legacy OR/XOR
      over an existing clip remains explicit backlog.
- [x] Legacy cosmetic pen-width scaling and geometric `ExtCreatePen`
      classification resolved.
- [x] Final deliverables refreshed and validated.
- [x] P2 items 1-9 implemented with their documented approximations.
- [x] P3 items 1-7 implemented or explicitly approximated as documented.
- [x] Section-3 out-of-scope gaps covered: missing chart types, full ECMA
      preset geometry table, native OFD pattern/mesh writing, and PDF mesh
      shading reading.

All P0-P3 plan items and the section-3 content gaps are complete for the
current corpus. The approximation residuals listed under each item remain
explicit. The package was refreshed after the section-3 work; only GMK changed
from the validated `60b8618` delivery.