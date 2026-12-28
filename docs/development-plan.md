# Development Plan

This plan turns the architecture audit into incremental, testable work. The
guiding rule is to keep the existing crate boundaries and Fixed IR contract,
and to remove duplicated renderer semantics before adding new document
features.

## Goals

1. One renderer contract and one prepared scene pipeline.
2. One shared text/font/glyph stack.
3. A reader that can load and render off the UI thread.
4. Cache budgets that cover pages, fonts, glyphs, atlases and images.
5. Feature combinations and public documentation that match reality.

Non-goals for the first pass:

- rewriting Flow IR or Fixed IR;
- adding annotations, forms or color management before the renderer pipeline is
  shared;
- replacing vello_cpu, tiny-skia or wgpu;
- changing format-adapter public APIs.

## Status

- Phase 0: complete.
- Phase 1: complete. All three renderers consume `PreparedScene` (paths,
  text and images) and cache the current page's prepared scene across tiles.
- Phase 2: complete. Font faces and glyph/atlas keys are content-addressed,
  glyph outlines are an entry-bounded LRU, the glyph atlas is a four-layer
  texture array that persists across pages, reclaims space by evicting the
  least-recently-used glyph and reusing its rectangle through a per-layer
  free-rect allocator, protects glyphs used by the current frame, and trims
  occupancy at frame start down to `atlas_reset_threshold`; new glyph bitmaps
  upload through one staging buffer. Image caches decode into quantized DPI
  tiers, evict the least recently used entry against their local byte budget,
  and can share one `CacheBudget` across CPU, tiny-skia and wgpu so a session
  stays within a single decoded-image limit. All three backends expose cache
  statistics.
- Render IR: complete for the current scope — `RenderPlan`, `PageSnapshot`,
  command bounds, `DevicePlan` tile culling, spatial index, multi-slot
  `DevicePlanCache`, `PageSnapshotCache` and reader `page_snapshot()` integration
  exist.
- Page/render service: `SnapshotService`, `RenderService` (CPU and wgpu) and
  `PipelineService` exist with compile-time inline and `threaded` implementations,
  backend error events, `FontProviderFactory`, priority, generation filtering,
  bounded pending requests, arbitrary `origin_px` tiles, empty-flags wgpu contexts,
  shared wgpu context/service entry points, external/no-readback target output, GPU target copy, fit-to-target previews,
  fit-to-target output with tile metadata and DPI, device-lost error propagation,
  `Started` progress, `cancel()`,
  integration examples and a multi-page benchmark; the reader consumes render
  plans through its own plan scheduler instead of reopening documents.
- Phase 3: in progress. Page cache hits are O(1) via a clock-based LRU,
  and search exposes page progress callbacks; damaged pages have a placeholder
  API and prefetch reports progress and can be cancelled. Format page parsing, not
  plan building, dominates first-visit latency (measured 5–200 ms per OFD/PDF page
  versus about 1–2 ms for compaction and `RenderPlan` building), and it has to run
  on the session thread because `Document` is thread-confined; the reader therefore
  prefetches pages during idle instead of blocking the scroll path, pays the
  renderer's lazy device warm-up with one hidden tiny render while the UI is still
  opening, and keeps its session footprint bounded (a 30-page run measured a flat
  working set, with the shared decoded-image budget plateauing instead of growing).
  On native targets, `PageLoader` (behind the `threaded` feature) now moves the
  document source and parsing onto a worker thread and returns immutable
  `Arc<Page>` values for cancellable requests and prefetches.

## Phase 0: Feature matrix and contract correctness

Deliverables:

- `ofdbox_folio::render` is exported for every renderer feature independently:
  `cpu`, `tiny-skia`, `gpu27` and `gpu30`; no feature requires another renderer
  by accident.
- CI builds and tests `tiny-skia` independently from the default CPU feature.
- CI checks the facade with each renderer feature and without default features.
- Documentation states current backend capabilities accurately.

Acceptance:

```text
cargo check -p ofdbox-folio --no-default-features --features ofd,layout,tiny-skia
cargo check -p ofdbox-folio --no-default-features --features ofd,layout,gpu30
cargo test  -p ofdbox-folio-render --no-default-features --features tiny-skia
cargo test  -p ofdbox-folio-render --no-default-features --features wgpu30
```

## Phase 1: Shared prepared scene

Deliverables:

- A backend-neutral `PreparedScene` (display list) in `ofdbox-folio-render`:
  - page-space paths, glyph runs, images, clip stacks and paints;
  - bounds and a simple spatial index for region culling;
  - no backend types in its public surface.
- `prepare_scene(page_or_scene, dpi_bucket)` with a cache keyed by scene
  identity plus DPI bucket.
- `CpuRenderer` and `TinySkiaRenderer` consume the prepared scene for a first
  vertical slice: solid paths and images.
- `WgpuBackend` consumes the prepared text placements instead of walking the
  scene tree per tile.

Acceptance:

- Rendering the same page region from the prepared scene is pixel-identical to
  the current backend within the existing anti-aliasing tolerance.
- Two tiles of one page reuse one prepared scene; no second font-face parse or
  glyph lookup for the same page.
- A benchmark shows no regression at 48 DPI and fewer CPU cycles per tile.

## Phase 2: Shared text and resource management

Deliverables:

- `TextEngine` with a content-addressed font-face cache and a glyph cache keyed
  by `(font fingerprint, glyph id, pixel size, bold)`.
- Atlas manager with a byte budget, growth policy and eviction; atlas uploads
  are batched per render batch.
- Image cache with LRU eviction, DPI tiers and an explicit decoded-byte budget
  shared by all backends.
- Unified cache statistics exposed through the renderer API.

Acceptance:

- Switching between pages with different font subsets does not re-parse the
  same font file.
- A long paging session keeps renderer memory under the configured budget.
- Atlas exhaustion degrades to eviction, never to silently missing text.

## Phase 3: Reader concurrency

Deliverables:

- A `PageLoader` worker that owns the `DocumentSource`; the UI thread only sends
  requests and receives `Arc<Page>` results.
- Cancellable prefetch and search with progress callbacks.
- A placeholder page API for damaged pages, so callers do not need to special
  case every page error.
- `Document` becomes a thread-safe handle; `Page` stays immutable and cheap to
  clone.

Acceptance:

- Opening a large document and jumping to page N never blocks the UI thread on
  page parsing.
- Cancelling a search stops loading further pages.
- Damaged pages return a stable placeholder and a diagnostic without
  invalidating other pages.

## Phase 4: IR capabilities

Only after Phases 1-2:

- blend modes and soft masks;
- independent transparency groups;
- pattern/mesh fills and optional content groups;
- annotations, forms and signatures;
- color management (ICC/CMYK/spot colors).

Each capability needs one IR representation and one prepared-scene primitive;
backends may report it as unsupported through capabilities, but must not
silently reinterpret it.

## Phase 5: Quality gates

- Golden-image corpus for OFD, PDF and DOCX text, images, clips and gradients
  (still open).
- Fuzz targets for OFD/PDF/DOCX package and page parsing (deterministic
  mutation smoke tests now cover OFD/PDF fixtures and generated DOCX/PPTX packages in
  `crates/ofdbox-folio/tests/malformed.rs` and `malformed_office.rs`; coverage-guided fuzz targets remain
  open).
- CI benchmark smoke test with a generous regression threshold.
- `cargo doc` link checks and a documentation test for feature combinations.

## Recommended order for the first iteration

1. Phase 0 (this branch).
2. Phase 1 vertical slice: `PreparedScene` for solid paths and images, then
   text.
3. Phase 2 atlas/cache manager.
4. Phase 3 reader worker.
5. Phase 4 capabilities.

## Deferred Optimization Backlog

The following capabilities are intentionally lower priority than renderer
performance, fallback coverage and general reading/writing completeness. They
remain known gaps to revisit later.

### AcroForm filling and appearances

- Extend interactive filling beyond simple text, choice and button widgets:
  comb fields, radio groups, list boxes, richer auto-sizing and wrapping, rich
  text, and XFA handling.
- Preserve `/NeedAppearances` and untouched appearances where appropriate
  instead of always clearing the document flag.
- Make form editing available on the default reader feature path, or provide a
  unified read-fill-export entry point.
- Preserve AcroForm fields and their appearances when writing Fixed IR exports.

### Signature algorithms and validation

- Add non-RSA / non-ECDSA-P-256 algorithms, including ECDSA P-384/P-521,
  RSA-PSS and Ed25519.
- Support external CRL/OCSP sources and RFC 3161 timestamp / CAdES validation
  evidence.
- Improve signature appearance rendering and signature field handling.
