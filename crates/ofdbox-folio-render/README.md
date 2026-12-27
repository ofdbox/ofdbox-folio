English | [简体中文](README.zh-CN.md)

# ofdbox-folio-render

Bitmap rendering for [`ofdbox-folio`](../../README.md): it rasterizes Fixed IR pages and scenes on the CPU and, behind the optional `wgpu` feature, on the GPU.

## Public Entry Points

- `RenderCacheStats` reports cached fonts, glyphs, images and image bytes for all three renderers; the CPU and tiny-skia `cache_stats()` and wgpu `render_cache_stats()` return it.
- `RenderPlan::from_scene()` resolves a Fixed IR scene into a backend-neutral command list; `PageSnapshot::from_page()` adds the text layer, links and page info for the parse/render thread boundary; `DevicePlan` culls a plan to one DPI/tile; `PageSnapshotCache` and `DevicePlanCache` provide page/tile reuse. with explicit layer/clip commands; `CpuRenderer` and `TinySkiaRenderer` expose `render_plan()` / `render_plan_region()` (and the older `render_prepared*` aliases); the wgpu backend consumes it for path, text and image draws and caches the current page's prepared scene.
- `CpuRenderer` (`new()` / `with_defaults()`) draws a `Page` or `Scene` with `render_page()` / `render_scene()` into an `RasterTarget`; `render_scene_region()` refreshes one tile using `RenderRegion`. `clear_caches()`, `report()` and `take_report()` expose cache control and per-image diagnostics.
- `RenderOptions` sets the page background, the maximum decoded image pixels and the decoded-image cache byte budget.
- `CacheBudget` is a decoded-image byte budget that several renderers can share: `CpuRenderer::with_shared_budget()`, `TinySkiaRenderer::with_shared_budget()` and `WgpuBackend::from_shared_with_budget()` charge their image caches to it, and when the combined size exceeds the limit the oldest entries are evicted across all participating backends. `CacheBudget::used()` and `CacheBudget::limit()` expose the accounting.
- `decode_image()`, `decode_image_tier()` and `detect_format()` handle PNG, JPEG, BMP, JBIG2 and TIFF bytes; `DecodedImage` can apply a grayscale mask.
- With the `wgpu` feature (facade feature `gpu`): `WgpuContext` (`new()` uses empty `InstanceFlags`; `new_from_env()` is the opt-in diagnostic path), `WgpuContext::from_device_queue()`, `WgpuTarget`, `WgpuReadback`, `WgpuCapture`, `WgpuCapabilities`, `WgpuOptions` (image cache bytes, tile cache entries, prepared scenes, glyph entries, atlas size, atlas layers and the atlas reset threshold), `WgpuCacheStats` and `WgpuBackend` (`new()`, `from_shared()` or the shared-budget constructors); without it, `WgpuBackend` is a placeholder whose `draw()` returns `Unsupported`.

### Example

```rust
use ofdbox_folio::render::{WgpuBackend, WgpuCapture, WgpuContext, WgpuTarget};

let backend = WgpuBackend::new(WgpuContext::new_blocking()?)?;
let target = WgpuTarget::new(backend.context(), page.display_size(), 144.0)?;
backend.render_to_target(&page.content, &target)?;
let rgba = target.read_rgba(backend.context())?;

// Reusable capture: one submission for render + readback, reused per tile size.
let mut capture = backend.create_capture(512, 512, 144.0)?;
backend.start_capture_page_region(&mut capture, &page, (0.0, 0.0))?;
let tile_a = capture.wait()?;
backend.start_capture_page_region(&mut capture, &page, (512.0, 0.0))?;
let tile_b = match capture.try_wait()? {
    Some(pixels) => pixels,
    None => capture.wait()?,
};
```

Tiles whose scene contains blurred shadows can reserve context around each
logical tile:

```rust
let margin = backend.shadow_margin_px(&page.content, 144.0);
let mut tile = backend.create_capture_with_margin(1024, 1024, margin, 144.0)?;
let pixels = backend.capture_page_region(&mut tile, &page, (0.0, 0.0))?;
// `pixels` is 1024x1024; the backing target and readback are padded by `margin`.
```

## Coverage

### CPU Renderer

The CPU renderer is built on `vello_cpu` and consumes Fixed IR only; it is unaware of the source document format. It draws Fixed IR scenes (paths, text and images) into RGBA8 targets at a chosen DPI, supports whole-page and tile-sized region rendering for incremental display, and caches decoded images under a byte budget, evicting the least recently used entry once it is exceeded. With `CacheBudget` the decoded-image cache is additionally bounded by the budget shared with other renderers. When a radial shading cannot be painted directly by `vello_cpu`, the CPU renderer evaluates its fallback gradient image only for the visible part of the current target; tile renders do not allocate a full-object bitmap, and the full-image sampling grid is preserved so region and whole-page renders agree.

### tiny-skia Backend

The optional `tiny-skia` feature provides `TinySkiaRenderer`, an alternative
software renderer built on `tiny-skia`. It supports solid and gradient path
fills/strokes, glyph outlines, RGBA images with masks, clip paths and group
opacity, and exposes the same page/tile rendering API as `CpuRenderer`. Drop
shadows use a separable Gaussian blur with the same radius and sampling step as
the GPU compositor.

Enable it with:

```text
cargo build -p ofdbox-folio-render --features tiny-skia
```

### GPU Backend

The `wgpu` feature of `ofdbox-folio-render` (facade `gpu`) provides the compute backend; `gpu` is off by default.

The GPU backend renders full Fixed IR scenes: solid and gradient paths and text,
nested clipping, blend modes, group opacity, soft masks, tiling patterns,
knockout groups, drop shadows and RGBA images. Path strokes honor line caps,
joins, miter limits, dashes and dash offsets, and curves and arcs are flattened
at zoom-aware tolerance. The scene planner builds source-ordered GPU operations
and composites explicit offscreen layers in one submit; no render command falls
back to the CPU renderer.

`WgpuTarget::from_texture()` wraps a caller-owned `Rgba8Unorm` texture (storage + render attachment usage) so rendering can complete without `read_rgba()`; `texture()` and `view()` expose the backing target; `copy_to_texture()` performs the GPU-side copy into a display texture; `with_transparent_background()` / `with_background()` control the clear color used before wgpu rendering. Embedded renderers should share the host device with `WgpuContext::from_device_queue` + `WgpuBackend::from_shared` instead of creating a second GPU device. `WgpuContext::new()` deliberately disables backend validation/debug layers; wgpu 27 can otherwise enable the D3D12 debug layer in debug builds and reset the GPU in processes that already own a display device. `WgpuBackend::diagnostics()` returns deduplicated warnings (for example image decode failures, image commands without a drawable size and unknown future paint/blend variants) and `take_diagnostics()` drains them; direct `render_plan_region`/capture-plan renders inspect the prepared plan once per `PreparedScene` as well. `WgpuCapabilities` keeps its existing fields and adds helper methods such as `supports_soft_masks()`, `supports_knockout_groups()`, `supports_tiling_patterns()`, `supports_drop_shadows()` and `supports_isolated_groups()`.

The backend's scene planner emits source-ordered GPU operations for paths, text,
images, layers, masks, tiling cells, knockout groups, clipped clip stacks and
shadows. Group opacity, blend modes, soft masks and clipping composite
explicit premultiplied RGBA offscreen textures on the GPU; all PDF blend modes
are evaluated in a compositing shader, soft masks convert alpha or luminosity
coverage with optional transfer tables, and shadows render per-child silhouette
layers with a separable Gaussian blur before compositing. Nested clips are
retained as clip range lists evaluated with 4-subsample coverage per fragment by
paths, text, images and layer composites. Tiling pattern cells are expanded
against the device grid and target viewport without leaving the GPU. Glyphs are batched into one instanced text draw, and all
image quads share one render pass. Text glyphs are rasterized into a four-layer R8 atlas array that persists across pages and
reclaims space by evicting the least recently used glyph into a reused
rectangle, so changing pages no longer resets the atlas; glyphs used by the
current frame are never evicted, and a frame-start trim keeps occupancy under
`WgpuOptions::atlas_reset_threshold`. Glyph raster sizes follow a geometric ladder
and large glyphs use fewer supersamples, so zooming reuses cached glyphs instead
of rasterizing every integer pixel size; if a glyph does not fit, the atlas falls
back to a smaller raster tier and remembers it for that requested size. The text
fragment shader samples glyph coverage before evaluating clips and gradients, and
discards zero-coverage fragments. New glyph bitmaps are uploaded through one
staging buffer per frame and copied in the main command encoder; images are
decoded once and cached as GPU textures. `WgpuBackend::render_page` is the page-level entry point,
`render_page_region` renders a tile of a page for incremental refresh, and
`examples/wgpu_compare.rs` in the facade renders a page with both backends and
reports the pixel difference.

### Reusable GPU Tile Capture

`WgpuCapture` owns one reusable `WgpuTarget` and `WgpuReadback` buffer for a
fixed width, height, and DPI. `WgpuBackend::create_capture` creates it, and
`start_capture_region`, `start_capture_page_region`, or
`start_capture_plan_region` encode the scene render and texture-to-buffer copy in
one command buffer and submit once. Call `try_wait()` to poll without blocking or
`wait()` to block until compacted RGBA8 rows are available; `capture_region`,
`capture_page_region`, and `capture_plan_region` are blocking convenience
wrappers. Multiple `WgpuCapture` values can be in flight at once so a caller can
overlap GPU work for one tile with PNG encoding or transport for another.

Each capture accepts only one in-flight submission; starting another before the
previous one finishes returns an error. The target and readback buffer may be
reused after `wait()` or `try_wait()` returns pixels; background color can be
reset with `set_background` between captures. Changing target dimensions or DPI
requires a new capture. Dropping a capture with pending work abandons that
readback and does not block. The returned `Vec<u8>` is dense RGBA8 with row
padding removed and is independent of the reused staging buffer. Readback only
needs a `COPY_SRC` target texture; `WgpuReadback` can also be used directly with
any same-size `WgpuTarget` through `read_target`.

Targets, readbacks and captures are limited to `WgpuTarget::MAX_DIMENSION`
(4096 pixels per side, additionally clamped by the device's
`max_texture_dimension_2d`) and `WgpuTarget::MAX_PIXELS` (16,777,216 pixels);
this is a hard cap below some device limits. Oversized requests and zero
dimensions passed to `from_pixels`, readback or capture constructors fail with
an explicit error before allocation; `WgpuTarget::new(Size)` clamps a zero-sized
request to a 1x1 target. Pages larger than that are rendered as tiles, never as
a hidden page-sized GPU target. Readback allocation also checks the device
`max_buffer_size`. The 1024 target output matches four 512 tiles exactly or
within one channel level from projection rounding, and 2048 targets are
supported for manual experiments; choosing target size remains a caller policy.

Per-tile GPU resources are bounded: `WgpuOptions` caps glyph outlines, prepared
scenes, tile plans, glyph atlas layers and image bytes; the shared path-layer
texture pool keeps at most eight textures within a 64 MiB byte budget, full
target slot textures are capped at 256 MiB per planned frame and are returned
from the retained frame after completion. Tile plans are culled in device space
so off-screen leaves do not flatten geometry or rasterize glyphs. Context
ownership is checked for targets, readbacks, captures and GPU copies, and
`WgpuBackend::capabilities()` is derived from the device limits required by the
pipelines instead of returning unconditional `true`.
`examples/wgpu_text_bench.rs` in the facade compares fresh-target, synchronous
render, reused-target render, fresh-capture, reused-capture, and CPU modes (or
all modes in one process) with per-tile `start`/`wait` breakdowns (`legacy`,
`render`, `target`, `capture`, `reuse`, `cpu`, `all`).

See [GPU tile rendering performance](../../docs/wgpu-tile-performance.md) for
the API contract, benchmark procedure, and host measurements.

## Known Limitations

- The tiny-skia backend draws text fills and strokes. Synthetic bold is drawn when
  the producer encodes it as a thin text stroke (the OFD reader and layout
  engine do); the backend does not synthesize bold from font metadata alone.
- GPU text supports solid, linear-gradient and radial-gradient fills; synthetic
  bold is rendered by dilating the glyph coverage bitmap.
- Path and text clipping is evaluated per fragment against all active clip
  paths; layer clips are applied during GPU layer compositing.
- Radial text gradients support the two-point conical form plus optional
  ellipse squash/rotation.
- Full-scene compositing has documented parity limitations: tiny-skia and GPU
  implement non-isolated transparency-group backdrops, including knockout groups;
  CPU inherits the backdrop for clip-only groups and layered groups through
  backdrop snapshots, including nested non-isolated groups opened inside tiling
  and shadow sub-renders; layers opened outside those sub-renders remain
  approximated—and
  Gaussian shadow blur is tile-local and cannot sample
  neighboring tiles at target boundaries unless captures reserve context with
  `create_capture_with_margin`. GPU image-decode failures, image commands without
  a drawable size and unknown future paint/blend variants are reported through
  `WgpuBackend::diagnostics()`/`take_diagnostics()`; `supports_isolated_groups()`
  returns `true`. Captures without a margin still clip blur at their target
  boundary.
- GPU tests that need an adapter, or the Windows Arial font for text tests,
  skip when those resources are unavailable, so a CI runner without a GPU
  adapter does not exercise the GPU pipeline.
- The CPU renderer remains the reference implementation for pixel-parity tests.
- The GPU backend exists only with the `wgpu` feature; the default build exposes a placeholder `WgpuBackend` that reports `Unsupported`.

## See Also

- [Architecture](../../docs/architecture.md) · [架构](../../docs/architecture.zh-CN.md)
- [ofdbox-folio-ir](../ofdbox-folio-ir) — the `Page`, `Scene`, paint, image and font types consumed here.
- [ofdbox-folio-ofd](../ofdbox-folio-ofd) · [ofdbox-folio-pdf](../ofdbox-folio-pdf) — the adapters that produce the pages this crate renders.
- [ofdbox-folio](../ofdbox-folio) — the facade exposing rendering behind the `cpu` and `gpu` features.
