# GPU Tile Rendering Performance — Folio Work Packages Report

**Scope:** Folio packages from `gpu-tile-performance-optimization-plan.md` (F0–F6), implemented in `ofdbox-folio`.
**Baseline:** folio `main` `c17189d` (includes the full GPU scene compositor).
**Status:** implementation and host benchmarks complete; Android/device verification and reader-side integration remain in `ofdbox-reader`.

## Implemented API (F1–F3)

- `WgpuCapture`: reusable target (texture/view) + readback buffer for fixed `(width, height, dpi)`; created via `WgpuBackend::create_capture` or `WgpuCapture::new`.
  - `start_capture_region`, `start_capture_page_region`, `start_capture_plan_region`: encode the scene render and texture-to-buffer copy into one command buffer and submit once.
  - `try_wait()` polls without blocking; `wait()` blocks and returns compacted dense RGBA8 (row padding removed); `capture_*` convenience methods combine start + wait.
  - One in-flight submission per capture; starting another is rejected. Background can be reset between captures (`set_background`); dimensions/DPI are fixed per capture. Multiple captures may be in flight concurrently (unit-tested), enabling overlap of GPU work for one tile with CPU work for another.
- `WgpuReadback`: reusable staging buffer for a fixed size, with `read_target` on `&mut self` enforcing one copy at a time. `WgpuTarget::read_rgba` keeps working through a fresh readback buffer.
- Limits: `WgpuTarget::MAX_DIMENSION = 4096`, `WgpuTarget::MAX_PIXELS = 16,777,216`, additionally clamped by the device `max_texture_dimension_2d`; oversized/zero targets and readbacks fail with explicit errors before allocation. Existing public APIs are unchanged. The renderer never allocates a hidden page-sized target; pages are rendered as tiles.

## Correctness tests added

- Reused target/readback matches the one-shot `render_region` + `read_rgba` path exactly for a 32x24 target.
- Readback row padding (13px-wide target, 256-byte rows) is compacted correctly and the buffer is reused for a second capture; mismatched target dimensions fail.
- Capture reuse across different scenes and a prepared plan; background reset; `try_wait` idle/invalid-origin/in-flight errors; `wait` without a capture fails.
- Two captures in flight simultaneously complete independently.
- 1024x1024 capture matches four 512x512 crops within 1 channel level (in practice exact or rounding-only).
- 1024 target capture; 2048 targets are accepted, executable and benchmarked (manual; no CI heavy test).
- Target limit rejection (dimension and page-sized attempts).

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

### Findings

- On this host, the GPU path is **2x–6.7x faster than the CPU path** across 512/1024/2048 tiles for both solid text and gradient text/paths (e.g. text 1024 reuse 2.49 vs CPU 7.89; gradient 2048 reuse 24.13 vs CPU 161.32).
- Capture/reuse removes or amortizes fixed setup: `start` drops to roughly 0.3–1.2 ms/tile for capture/reuse; readback + GPU completion (`wait`) dominates, especially for 2048 tiles (approximately 8–23 ms/tile; 16 MB staging readback plus mapping). Reused-target render-only times (0.5–13.3 ms/tile) show that much of the 2048 cost is the readback path rather than scene encoding.
- 1024 tiles amortize setup/readback better than 512 at the same total covered area; 2048 works and is within limits, but its single-tile latency (and 16 MB readback/mapping cost) makes it a poor first default. Recommend trying **1024** first in reader, with 2048 as an experiment.
- The CPU baseline here is from the host release build, so absolute numbers differ from the Android baseline in the plan. The directional result (GPU capture faster than CPU on both text and gradients) supports enabling GPU broadly on the host; the final mobile/device decision still requires the reader harness on the test phone.
- Remaining per-tile allocations are frame-scoped command resources (uniform/storage buffers, bind groups, glyph instance buffers, edge/clip uploads) retained by `FrameResources` until the capture completes and then dropped; caches and texture pools remain bounded by `WgpuOptions` and the 8-texture path-layer pool. Further buffer/bind-group pooling should be driven by device profile data.

## Verification performed

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio-render --no-default-features --features wgpu27 --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio-render --no-default-features --features wgpu30 --all-targets --locked --offline -- -D warnings`
- `cargo clippy -p ofdbox-folio --features gpu30 --all-targets --locked --offline -- -D warnings`
- `cargo test -p ofdbox-folio-render --no-default-features --features wgpu30 --locked --offline -- --test-threads=1` (121 passed)
- `cargo test -p ofdbox-folio-render --no-default-features --features wgpu27 --locked --offline -- --test-threads=1` (121 passed)
- `cargo test --workspace --locked --offline`
- `cargo test -p ofdbox-folio-render --no-default-features --features tiny-skia --locked --offline`
- `cargo test -p ofdbox-folio-pdf --no-default-features --features lopdf-pdf --locked --offline`
- `cargo doc --workspace --no-deps --locked --offline` with `RUSTDOCFLAGS=-D warnings`

## Remaining for reader/device work

- Integrate `WgpuCapture` pooling + `try_wait` pipelining in `ofdbox-reader` and rerun the phone harness (R0–R6); this report does not change reader fallback policy.
- No crate version bump was made; release coordination remains separate.

