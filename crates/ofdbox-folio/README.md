English | [简体中文](README.zh-CN.md)

# ofdbox-folio

`ofdbox-folio` is the facade crate of [OFDBox Folio](../../README.md): one reader for OFD, PDF, DOCX, PPTX, Markdown and restricted LaTeX, with page caching, selection, search and hit testing over Fixed IR.

## Quick Start

OFD, PDF and DOCX open through the same `Document` API; the format is probed from the file content unless `OpenOptions::format` says otherwise. OFD and PDF stay lazy, while DOCX is read into Flow IR and laid out eagerly, so all of its pages already exist once it is open. A `.tex`/`.latex` path selects the restricted LaTeX reader, and `Document::from_latex` is available when a caller already has bytes and LaTeX options:

```rust
use ofdbox_folio::{Document, OpenOptions};

let mut document = Document::open_path("input.ofd", OpenOptions::default())?;
let page = document.page(0)?;
// `document.page_snapshot(0)` returns an immutable Render IR snapshot
// for a parse/render thread boundary.
println!("{} x {} mm", page.display_size().width, page.display_size().height);

// PDF: the same call, the format is detected from the leading bytes.
let mut document = Document::open_path("input.pdf", OpenOptions::default())?;
let page = document.page(0)?;

// DOCX: read into Flow IR and laid out eagerly on open, so every page already exists.
let mut document = Document::open_path("input.docx", OpenOptions::default())?;
let page = document.page(0)?;

// LaTeX: the .tex extension selects the restricted document reader.
let mut document = Document::open_path("paper.tex", OpenOptions::default())?;
let page = document.page(0)?;
```

The bundled examples exercise the same API end to end:

```bash
cargo run -p ofdbox-folio --example ofd_to_png -- input.ofd output.png 0 96
cargo run -p ofdbox-folio --example ofd_search -- input.ofd query
```

## Unified API

Every format adapter implements `DocumentSource`, and `Document` drives any source through one page cache:

- **`Document`** — `open_path` / `open_bytes` to open, then `info`, `metadata`, `page_count`, `outline`, `attachments`, `page_info`, `page`, `page_text`, `text_position`, `prefetch`, `prefetch_around`, `cache_stats`, `clear_cache`, `font_names` and `load_fixed_document`.
- **`DocumentSource`** — the contract every format implements: `info`, `page_info`, `load_page`, `load_attachment`, plus optional `font_names` and `clear_caches`. `FixedDocumentSource` adapts a laid-out `FixedDocument` to the same contract.
- **`LaTeX`** — `Document::from_latex(bytes, fonts, &LatexOptions, ReaderOptions)` reads the restricted LaTeX subset and lays it out; `OpenOptions { format: Some(SourceFormat::Latex), .. }` and `.tex`/`.latex` paths use the same path. Path-based opening resolves relative image and `\input`/`\include` references against the `.tex` directory.
- **Laid-out documents are sources** — `Document::from_fixed` wraps a `FixedDocument` directly; `Document::from_flow` lays out a `FlowDocument` first (requires the `layout` feature). Both take `ReaderOptions` and reuse the cache, selection, search and hit-testing APIs.
- **Cache** — one `CacheOptions` per document, set through `OpenOptions::cache` or `ReaderOptions::cache`; see [Reader Cache](#reader-cache).
- **Search, selection and hit testing** — `search` / `search_all`, `selection_text`, `selection_rects` and `hit_test` read the text layer and return page-space geometry; see [Cross-Page Selection and Search](#cross-page-selection-and-search).

```rust
use ofdbox_folio::{
    ir::{FixedDocument, SourceFormat},
    Document, ReaderOptions,
};

// Wrap layout output so it reuses the same reader APIs as native OFD/PDF.
let fixed = FixedDocument::default(); // any laid-out document, e.g. from `ofdbox_folio::layout`
let mut document = Document::from_fixed(fixed, SourceFormat::Docx, ReaderOptions::default());
document.page(0)?;
```

## Loading Model

- **Metadata first (OFD/PDF)**: opening a native document parses only metadata, the page table, outlines and resource indexes; `DocumentSource::load_page()` parses a single page on demand.
- **DOCX is eager**: opening DOCX parses `word/document.xml` into Flow IR, runs layout with the supplied `FontProvider`, and wraps the resulting `FixedDocument` in `FixedDocumentSource`; all pages exist right after open. `Document::open_docx_with_page_callback` additionally reports finalized pages during single-pass layout and streams pages during the final pagination pass after multi-pass metadata stabilizes (falling back to reporting after layout if it does not stabilize), so callers can render the first page first.
- **LaTeX is eager**: a `.tex`/`.latex` path (or a `SourceFormat::Latex` hint or `Document::from_latex`) reads the restricted subset into Flow IR and lays it out immediately. Inline and display formulas are retained as `MathRun` source and laid out by the RaTeX-backed math subsystem into vector paths; malformed formulas fall back to text with a diagnostic. Unsupported document commands and environments are reported as Flow IR diagnostics.
- **Layout output is a source**: `Document::from_fixed` and `Document::from_flow` expose the same cache, selection, search and hit-testing APIs for laid-out documents.
- **Immutable pages**: a `Page` can be cached and shared across threads; OFD/PDF never build all pages at once, while DOCX pages already exist after layout.
- **Shared resources**: fonts and images belong to the document, not to a page, so loading another page does not reload them.
- **Local damage**: a page that fails to load shows a placeholder and keeps its diagnostics; the rest of the document stays readable.
- **Untrusted input**: every format parser returns errors instead of panicking, bounded by limits on page count, decompression, image pixels and recursion depth; deterministic mutations of OFD/PDF fixtures and arbitrary bytes are exercised by the facade smoke tests.

## Performance Model

- **Lazy pages (OFD/PDF)**: first-screen time is independent of the total page count; memory is determined by the cache budget and the visible pages.
- **Separated resources**: fonts and images are shared by content; images decode into quantized DPI tiers and are cached under the renderer budget; the encoded source is still decoded at full resolution before downscaling.
- **Prepared geometry**: `PreparedScene` resolves the Fixed IR tree into a backend-neutral command list; all three renderers consume it for paths, text and images and cache the current page's prepared scene across tiles.
- **Independent text layer**: drawing order is not reading order; the text layer stores line boxes, baselines and character mappings, so selection and search do not re-parse the page.
- **Eager DOCX layout**: DOCX is parsed into Flow IR and fully laid out when opened; page count and layout cost are paid up front, and the page cache then caches laid-out pages. `Document::open_docx_with_page_callback` reports finalized pages during single-pass layout and streams pages during the final pagination pass after multi-pass metadata stabilizes (falling back to reporting after layout if it does not stabilize), allowing first-page-first rendering.

## Background Page Loader

On native targets, the optional `threaded` feature provides `PageLoader`:

```rust
let mut loader = PageLoader::open_path("document.pdf")?;
let request = loader.request(3);
// Poll try_recv() for PageLoaderEvent::Loaded { request, page, error }.
let prefetch = loader.prefetch(4);
loader.cancel(prefetch);
let away = loader.prefetch_around(3, 2);
```

`PageLoader::spawn` opens the document inside the worker, so the source and
`Document` stay thread-confined; only `Arc<Page>` values, request identifiers
and errors cross the boundary. `request()` loads a page (damaged pages become
placeholders carrying the error), `prefetch()` warms the worker's cache,
`prefetch_around()` queues a range, and `cancel()` skips queued work and
suppresses events that were already queued. `open_path`, `open_path_with` and
`open_bytes` take a `PageLoaderOptions` with an optional format hint, cache
budget and document password.

## Page Snapshot Service

The optional `threaded` feature provides `service::SnapshotService`:

```text
without threaded: request() loads on the caller thread
with threaded:    a worker owns Document and returns PageSnapshot values
```

Only `Arc<PageSnapshot>` crosses the thread boundary; `Document` remains
thread-confined and does not need to implement `Send`.

`threaded-render` adds `service::RenderService`. It owns a CPU or wgpu renderer,
accepts `RenderRequest`, emits `Started` / `Frame` / `Error`, and supports
`cancel()`. The same API renders inline when the feature is off. Embedded wgpu
renderers should use `RenderService::new_with_shared_context` (and
`PipelineService::open_path_with_shared_context`) so the host device is reused
instead of creating a second GPU device. wgpu device-lost messages surface as
`RenderEvent::Error` / `PipelineEvent::Error`. `request_to_target()` renders into a
caller-provided `WgpuTarget` and emits a target event instead of readback RGBA.
`request_fit()` scales and centers a whole page into a requested bitmap size;
`request_fit_to_target()` combines fit scaling with the no-readback target path;
`PipelineEvent::Target` carries `width`, `height`, `origin_px` and `dpi` so
callers do not need to reverse-engineer fit padding or scale. Targets can be
configured with `with_transparent_background()` when padding must be
see-through.

`service::PipelineService` chains page loading and rendering with priority,
generation filtering and bounded pending requests. `RenderRequest` and
`PipelineRequest` carry `origin_px`, so the service renders any whole-page tile,
not just the page origin. `FontProviderFactory` lets a worker construct a custom
provider. See `examples/pipeline.rs` and `examples/pipeline_bench.rs`.

## Reader Cache

```rust
use ofdbox_folio::{CacheOptions, Document, OpenOptions};

let mut document = Document::open_path(
    "input.ofd",
    OpenOptions {
        cache: CacheOptions { max_bytes: 64 * 1024 * 1024 },
        ..OpenOptions::default()
    },
)?;

let page = document.page(0)?;      // parsed on first access and written to the cache
let page_again = document.page(0)?; // cache hit, returns the same Arc<Page>
document.prefetch(1)?;              // prefetch the next page
// prefetch_around_with_progress() reports pages and can stop early
let stats = document.cache_stats();
```

The cache is charged by page-structure bytes and evicts in LRU order; `max_bytes = 0` disables it. Fonts and images are document-level shared resources accounted separately, so the budget bounds page structure rather than the whole document footprint.

Parsing is observable through process-wide counters, which lets benchmarks and regression tests prove that a viewer opens a document once and parses every page at most once:

```rust
let before = ofdbox_folio::parse_stats();
let _ = document.page(0)?;          // parsed once…
let _ = document.page(0)?;          // …then a cache hit
let after = ofdbox_folio::parse_stats();
assert_eq!(after.pages_parsed - before.pages_parsed, 1);
// `reset_parse_stats()` clears the counters between measurements.
```

## Cross-Page Selection and Search

```rust
use ofdbox_folio::{ir::Point, Document, OpenOptions, SearchQuery, Selection, TextPosition};

let mut document = Document::open_path("input.ofd", OpenOptions::default())?;

let hits = document.search_all(&SearchQuery {
    text: "发票".to_owned(),
    case_sensitive: false,
    whole_word: false,
})?;
for hit in &hits {
    let page = hit.range.start.page;
    // hit.rects are rectangles in page space
}

let selection = Selection {
    anchor: TextPosition::new(0, 0, 2),
    focus: TextPosition::new(1, 0, 5),
};
let text = document.selection_text(&selection)?;
let rects = document.selection_rects(&selection)?;

let position = document.hit_test(0, Point::new(12.0, 18.0))?; // page coordinates, in millimetres
```

Search loads pages on demand and puts them into the cache; `search_with_progress` reports the page being searched so a caller can show progress or cancel through the hit callback. When a selection spans pages, the text is joined with newlines and pages are not re-parsed in between. Hit rectangles and selection rectangles are both in page space, so the caller only has to map them to its viewport.

## Error Isolation

- **Page-local failure**: a damaged page does not abort document loading; page_or_placeholder() returns a blank page with a CorruptPage diagnostic plus the original error, and the document keeps working.
- **Diagnostics are kept**: the reason for the failure stays available, so the caller can show the rest of the document and report the damaged page.
- **No collateral damage**: one bad page does not invalidate the cache or force other pages to be re-parsed.
- **Bounded by contract**: page-level failures return errors rather than panicking, and the limits on page count, decompression, image pixels and recursion depth still apply.

## See Also

- [Architecture](../../docs/architecture.md) — how the facade relates to IR, layout, rendering and the format adapters.
- [Layout contract](../ofdbox-folio-layout/CONTRACT.md) — the Flow → Fixed contract shared by layout and readers.
- [OFD adapter](../ofdbox-folio-ofd/README.md) — OFD probing, reading and writing.
- [PDF adapter](../ofdbox-folio-pdf/README.md) — PDF parsing, fonts and writing.
- [DOCX adapter](../ofdbox-folio-docx/README.md) — DOCX read/write and the Flow IR mapping.
- [Render](../ofdbox-folio-render/README.md) — CPU/GPU bitmap rendering of Fixed IR.
