# GPU Tile Rendering Performance — Folio Work Packages Report

**Scope:** Folio packages from `gpu-tile-performance-optimization-plan.md` (F0–F6), implemented in `ofdbox-folio`.
**Baseline:** folio `main` `c17189d` (full GPU scene compositor) plus `1a63da6` (reusable capture/readback).
**Status:** implementation, release-readiness fixes and host benchmarks complete; Android/device verification and reader-side integration remain in `ofdbox-reader`.

## Implemented API (F1–F3)

- `WgpuCapture`: reusable target (texture/view) + readback buffer for fixed `(width, height, dpi)`; created via `WgpuBackend::create_capture` or `WgpuCapture::new`. `WgpuBackend::create_capture_with_margin` / `WgpuCapture::new_with_margin` reserve a per-side render margin; origins remain logical tile coordinates, backing resources are padded, and `try_wait`/`wait` crop back to the logical output. `RenderPlan::shadow_margin_px(dpi)` / `WgpuBackend::shadow_margin_px(scene, dpi)` compute the required shadow context from all command shadows (`ceil((max(|dx|, |dy|) + 3 * blur) * dpi / 25.4) + 1`). Use the result to keep blurred shadows continuous across tiles.
  - `start_capture_region`, `start_capture_page_region`, `start_capture_plan_region`: encode the scene render and texture-to-buffer copy into one command buffer and submit once.
  - `try_wait()` polls without blocking; `wait()` blocks and returns compacted dense RGBA8 (row padding removed); `capture_*` convenience methods combine start + wait.
  - One in-flight submission per capture; starting another is rejected. Background can be reset between captures (`set_background`); dimensions/DPI are fixed per capture. Multiple captures may be in flight concurrently (unit-tested), enabling overlap of GPU work for one tile with CPU work for another.
  - Poll/map failures clear in-flight state, drop pending resources and unmap the staging buffer so the capture/readback can be reused; targets, readbacks, captures and copies validate shared device ownership.
- `WgpuReadback`: reusable staging buffer for a fixed size, with `read_target` on `&mut self` enforcing one copy at a time and validating context/target ownership plus the device `max_buffer_size`. `WgpuTarget::read_rgba` keeps working through a fresh readback buffer.
- Limits: `WgpuTarget::MAX_DIMENSION = 4096`, `WgpuTarget::MAX_PIXELS = 16,777,216`, additionally clamped by the device `max_texture_dimension_2d`; oversized targets/readbacks fail with explicit errors before allocation. These caps are a behavior change from accepting up to the device limit. `WgpuTarget::new(Size)` clamps zero-sized page requests to 1x1; `from_pixels`, readback and capture constructors reject zero dimensions. The renderer never allocates a hidden page-sized target; pages are rendered as tiles. `WgpuBackend::capabilities()` is derived from the device limits required by the pipelines rather than returning unconditional `true`.

## Correctness tests added

- Reused target/readback matches the one-shot `render_region` + `read_rgba` path exactly for a 32x24 target.
- Readback row padding (13px-wide target, 256-byte rows) is compacted correctly and the buffer is reused for a second `read_target` call; mismatched target dimensions and cross-context targets fail.
- Capture reuse across different scenes and a prepared plan; background reset; `try_wait` idle/invalid-origin/in-flight errors; `wait` without a capture fails.
- Two captures in flight simultaneously complete independently.
- 1024x1024 capture matches four 512x512 crops within 1 channel level (in practice exact or rounding-only).
- 1024 target capture; 2048 targets are accepted, executable and benchmarked (manual; no CI heavy test).
- Target limit rejection (dimension and page-sized attempts) and cross-context
  target/readback rejection; readback allocation validates the device
  `max_buffer_size` before allocating.
- Tile-plan cache: fractional origins keep distinct plans, prepared scenes (and their paths) are retained by the cache, and styles/paints/clip rules/image transforms are part of the prepared-scene fingerprint.
- GPU path strokes honor widths, butt/square/round caps, miter/bevel joins, miter limits, dashes and dash offsets; curves and SVG arcs fill as curves rather than straight segments.
- Dense tiling expands all visible cells, restricts cells to the paint area and target viewport, and rejects extremely dense patterns explicitly instead of collapsing to one cell.
- Composite, text and image clip sampling uses 4-subsample antialiasing; large shadow blur radii are no longer clamped to 64 pixels.
- GPU tests requiring an adapter skip when none is available; text tests also require Windows Arial.

## F0/F5 Host Benchmark

Command (Windows host, release build; PNG encoding excluded; warmup pass excluded):

```text
cargo build -p ofdbox-folio --features gpu30 --example wgpu_text_bench --release
target/release/examples/wgpu_text_bench.exe <input.ofd> 0 <dpi> <tile> all <tiles> <repeats>
```

Modes:
- `legacy`: fresh target + synchronous `render_page_region` + fresh `read_rgba` (one copy submission + poll).
- `render`: fresh target + synchronous render only (no readback).
- `target`: reused target + synchronous render only.
- `capture`: fresh reusable capture per tile, render + readback in one submission.
- `reuse`: captures pooled per tile size, render + readback in one submission.
- `cpu`: `CpuRenderer::render_scene_region` on a fresh target (baseline).
- `all`: run all modes in one process (used for the table below).
- `start` = target/capture creation (when applicable) + CPU scene preparation/encoding + submit (or CPU raster for `cpu`; for `legacy`/`render`/`target` it includes the blocking render wait). `wait` = GPU completion + readback copy/mapping for capture/reuse (and readback for `legacy`).

Inputs:
- Solid text: `OFD文件/卫生局公文.ofd`, page 0, 1584 DPI (13097x18522).
- Gradient text/path: `.tmp/gradient-text-path.ofd`, page 0, 1600 DPI (12599x11339).

Representative per-tile ms (one all-mode run, repeats 5; host scheduling varies by roughly 10–30% between runs):

| Page | Tile | Tiles x repeats | legacy | capture | reuse | CPU |
|---|---:|---:|---:|---:|---:|---:|
| text | 512 | 16 x 5 | 1.24 | 1.09 | 1.09 | 2.21 |
| text | 512 | 105 x 5 | 2.41 | 1.70 | 1.79 | 3.27 |
| text | 1024 | 4 x 5 | 2.64 | 2.42 | 2.49 | 7.89 |
| text | 2048 | 1 x 5 | 9.36 | 9.04 | 8.77 | 34.19 |
| gradient | 512 | 16 x 5 | 2.31 | 1.96 | 1.96 | 4.95 |
| gradient | 1024 | 4 x 5 | 5.99 | 6.30 | 5.37 | 19.10 |
| gradient | 2048 | 1 x 5 | 22.96 | 29.22 | 24.13 | 161.32 |

Selected `start` / `wait` breakdown (ms/tile, same run):
- text 512 x105 reuse: start 0.52, wait 1.27; CPU 3.27 (`target` render-only 0.78).
- text 1024 reuse: start 0.32, wait 2.17; CPU 7.89 (`target` 0.60).
- text 2048 reuse: start 0.43, wait 8.33; CPU 34.19 (`target` 0.93).
- gradient 512 reuse: start 0.61, wait 1.36; CPU 4.95 (`target` 1.25).
- gradient 1024 reuse: start 0.84, wait 4.52; CPU 19.10 (`target` 2.74).
- gradient 2048 reuse: start 1.17, wait 22.96; CPU 161.32 (`target` 13.28).

An independent audit rerun on the same host measured a **1.5x–5.7x** GPU-capture/reuse speedup over CPU (text 512 x105: 0.87 vs 1.72 ms = 1.98x; gradient 512: 1.54 vs 2.31 ms = 1.50x; text 2048: 6.02 vs 30.97 ms = 5.14x). That rerun also found capture/reuse slightly slower than `legacy` for gradient 1024/2048 within run variance. Treat the speedup as host-specific and dependent on load/driver state.

### Findings

- On this host, CPU-vs-GPU capture/reuse comparisons range from about **1.5x to 6.7x** across runs (the original table shows 2x–6.7x; the audit rerun 1.5x–5.7x) for both solid text and gradient text/paths. It is not a guaranteed mobile speedup.
- Capture/reuse amortizes fixed setup: `start` drops to roughly 0.3–1.2 ms/tile for capture/reuse; readback + GPU completion (`wait`) dominates, especially for 2048 tiles (approximately 8–23 ms/tile; 16 MB staging readback plus mapping). Reused-target render-only times (0.5–13.3 ms/tile) show that much of the 2048 cost is the readback path rather than scene encoding.
- The benchmark uses blocking `capture.wait()`; it does not measure overlap from `try_wait()` pipelining or PNG encoding / WebView transport. On Android the earlier legacy baseline was ~10 ms/tile GPU vs ~3.8 ms/tile CPU including PNG, so device measurements remain essential.
- 1024 tiles amortize setup/readback better than 512 at the same total covered area; 2048 works and is within limits, but its single-tile latency (and 16 MB readback/mapping cost) makes it a poor first default. Recommend trying **1024** first in reader, with 2048 as an experiment, and avoid concurrent 2048 captures on memory-constrained devices.
- The CPU baseline here is from the host release build, so absolute numbers differ from the Android baseline in the plan. The final mobile/device decision still requires the reader harness on the test phone.

## Bounds and known full-scene limitations

- Per-capture memory is target + readback: 512 = 2 MiB, 1024 = 8 MiB, 2048 = 32 MiB, 4096 = 128 MiB; a capture margin pads both sides, so a 1024 tile with a 48px margin allocates 1120x1120 resources (about 9.6 MiB). Each capture permanently owns those buffers until dropped or cleared. Each in-flight frame additionally holds `slot_count` full-target slot textures plus scratch buffers; plans fail explicitly when `slot_count * width * height * 4` exceeds 256 MiB.
- The shared path-layer texture pool holds at most 8 textures **and** 64 MiB total; `clear_caches` releases it. Default `WgpuOptions` also includes a ~64 MiB glyph atlas and 64 MiB image cache; mobile readers should override options and pool captures by bytes (the reader experiment uses ~8 MiB).
- `FrameResources` drops per-op buffers/bind groups after each capture instead of pooling them, so temporary memory scales with ops per tile x captures in flight; further pooling should be driven by device profile data.
- Non-isolated group backdrop behavior is implemented in tiny-skia and GPU, including knockout groups; CPU inherits the backdrop for clip-only groups and layered groups via snapshots, including nested non-isolated groups opened in the same traversal, while layers spanning tiling or shadow sub-renders remain approximated.
- Group shadows use one shared silhouette across their children. Gaussian shadow blur is tile-local at target boundaries, where samples outside the tile contribute transparent weight and can show seams; `create_capture_with_margin` provides the padded context for seamless tiled captures and crops the logical tile on return.
- GPU image-decode failures, image commands without a drawable size and unknown
  future `Paint`/`BlendMode` variants are recorded through
  `WgpuBackend::diagnostics()`/`take_diagnostics()`; direct prepared-plan renders
  inspect each plan once.
- `WgpuCapabilities` keeps its existing public field set for reader
  compatibility; fields reflect the device limits required by all supported
  pipelines. Additive helper methods report soft masks, knockout groups, tiling
  patterns and drop shadows; `supports_isolated_groups()` returns `true`.
- GPU pipelines were exercised on a real Windows host adapter; Android/GLES devices remain unverified, and CI runners without an adapter skip the GPU tests.

## Verification performed

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio-render --no-default-features --features wgpu27 --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio-render --no-default-features --features wgpu30 --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio --features gpu30 --all-targets --locked --offline -- -D warnings`
- `cargo test -p ofdbox-folio-render --no-default-features --features wgpu30 --locked --offline -- --test-threads=1` (129 passed with an adapter)
- `cargo test -p ofdbox-folio-render --no-default-features --features wgpu27 --locked --offline -- --test-threads=1` (129 passed with an adapter)
- `cargo test --workspace --locked --offline`
- `cargo test -p ofdbox-folio-render --no-default-features --features tiny-skia --locked --offline`
- `cargo test -p ofdbox-folio-pdf --no-default-features --features lopdf-pdf --locked --offline`
- `cargo doc --workspace --no-deps --locked --offline` with `RUSTDOCFLAGS=-D warnings`

## Remaining for reader/device work

- Integrate `WgpuCapture` pooling + `try_wait` pipelining in `ofdbox-reader` and rerun the phone harness (R0–R6); this report does not change reader fallback policy.
- Verify the new hard caps, bounded layer pool and parity fixes on Android/GLES hardware and enable broader reader gates only after device evidence.
- No crate version bump was made; release coordination remains separate.
