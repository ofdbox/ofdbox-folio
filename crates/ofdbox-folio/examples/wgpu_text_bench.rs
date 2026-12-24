//! Benchmarks wgpu tile rendering for a page, including readback.
//!
//! ```text
//! cargo run -p ofdbox-folio --features gpu30 --example wgpu_text_bench -- \
//!     input.ofd [page] [dpi] [tile] [mode] [max_tiles] [repeats]
//! ```
//!
//! Modes:
//! - `legacy`: fresh target, render, and fresh readback buffer per tile;
//! - `render`: fresh target and render only (no readback);
//! - `target`: reused target and render only (no readback);
//! - `capture`: fresh reusable capture per tile, render plus readback in one submission;
//! - `reuse`: reused captures per tile size, render plus readback in one submission;
//! - `cpu`: CPU renderer on a fresh target (comparison baseline);
//! - `all`: run every mode in one process for a directly comparable table.
//!
//! The first pass warms caches and captures; reported timings cover `repeats`
//! timed passes over the selected tiles. PNG encoding is excluded. `start` is
//! target/capture setup plus command encoding and submission (or the blocking
//! render for `render`/`legacy`); `wait` is GPU completion plus readback/mapping.

use std::collections::HashMap;
use std::env;
use std::hint::black_box;
use std::time::{Duration, Instant};

use ofdbox_folio::fonts::SystemFonts;
use ofdbox_folio::render::{
    CpuRenderer, RasterTarget, RenderOptions, RenderRegion, WgpuBackend, WgpuCapture, WgpuContext,
    WgpuTarget,
};
use ofdbox_folio::{Document, OpenOptions};

struct BatchTimings {
    start: Duration,
    wait: Duration,
}

#[allow(clippy::too_many_arguments)]
fn run_batch(
    backend: &WgpuBackend,
    page: &ofdbox_folio::ir::Page,
    mode: &str,
    tiles: &[(u32, u32, u32, u32)],
    dpi: f64,
    captures: &mut HashMap<(u32, u32), WgpuCapture>,
    targets: &mut HashMap<(u32, u32), WgpuTarget>,
    cpu: &mut CpuRenderer,
    page_scene: &ofdbox_folio::ir::Scene,
) -> Result<BatchTimings, Box<dyn std::error::Error>> {
    let mut timings = BatchTimings {
        start: Duration::ZERO,
        wait: Duration::ZERO,
    };
    for &(x, y, width, height) in tiles {
        let origin = (f64::from(x), f64::from(y));
        match mode {
            "render" => {
                let started = Instant::now();
                let target = WgpuTarget::from_pixels(backend.context(), width, height, dpi)?;
                backend.render_page_region(page, &target, origin)?;
                black_box(target.width());
                timings.start += started.elapsed();
            }
            "target" => {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    targets.entry((width, height))
                {
                    entry.insert(WgpuTarget::from_pixels(
                        backend.context(),
                        width,
                        height,
                        dpi,
                    )?);
                }
                let target = targets
                    .get(&(width, height))
                    .expect("target inserted above");
                let started = Instant::now();
                backend.render_page_region(page, target, origin)?;
                black_box(target.width());
                timings.start += started.elapsed();
            }
            "legacy" => {
                let started = Instant::now();
                let target = WgpuTarget::from_pixels(backend.context(), width, height, dpi)?;
                backend.render_page_region(page, &target, origin)?;
                timings.start += started.elapsed();
                let started = Instant::now();
                let pixels = target.read_rgba(backend.context())?;
                timings.wait += started.elapsed();
                black_box(pixels.len());
            }
            "capture" => {
                let started = Instant::now();
                let mut capture = backend.create_capture(width, height, dpi)?;
                backend.start_capture_page_region(&mut capture, page, origin)?;
                timings.start += started.elapsed();
                let started = Instant::now();
                let pixels = capture.wait()?;
                timings.wait += started.elapsed();
                black_box(pixels.len());
            }
            "reuse" => {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    captures.entry((width, height))
                {
                    entry.insert(backend.create_capture(width, height, dpi)?);
                }
                let capture = captures
                    .get_mut(&(width, height))
                    .expect("capture inserted above");
                let started = Instant::now();
                backend.start_capture_page_region(capture, page, origin)?;
                timings.start += started.elapsed();
                let started = Instant::now();
                let pixels = capture.wait()?;
                timings.wait += started.elapsed();
                black_box(pixels.len());
            }
            "cpu" => {
                let started = Instant::now();
                let mut target = RasterTarget::from_pixels(width, height, dpi)?;
                cpu.render_scene_region(page_scene, &mut target, RenderRegion::new(origin, dpi))?;
                black_box(target.data().len());
                timings.start += started.elapsed();
            }
            other => return Err(format!("unknown benchmark mode: {other}").into()),
        }
    }
    Ok(timings)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let input = args.next().ok_or("missing input")?;
    let page_index = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    let dpi = args
        .next()
        .map(|value| value.parse::<f64>())
        .transpose()?
        .unwrap_or(48.0);
    let tile = args
        .next()
        .map(|value| value.parse::<u32>())
        .transpose()?
        .unwrap_or(512);
    let mode = args.next().unwrap_or_else(|| "legacy".to_owned());
    let max_tiles = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(usize::MAX);
    let repeats = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(1)
        .max(1);
    let mut document = Document::open_path(
        &input,
        OpenOptions {
            font_provider: Some(Box::new(SystemFonts::new())),
            ..OpenOptions::default()
        },
    )?;
    let page = document.page(page_index)?;
    let size = page.display_size();
    let width = (size.width * dpi / 25.4).ceil() as u32;
    let height = (size.height * dpi / 25.4).ceil() as u32;

    let started = Instant::now();
    let context = WgpuContext::new_blocking()?;
    let backend = WgpuBackend::new(context)?;
    let init_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut tiles = Vec::new();
    let mut y = 0;
    'rows: while y < height {
        let mut x = 0;
        while x < width {
            let w = (width - x).min(tile);
            let h = (height - y).min(tile);
            tiles.push((x, y, w, h));
            if tiles.len() >= max_tiles {
                break 'rows;
            }
            x += tile;
        }
        y += tile;
    }

    let page_scene = page.composed_scene();
    let modes: Vec<&str> = if mode == "all" {
        vec!["legacy", "render", "target", "capture", "reuse", "cpu"]
    } else {
        vec![mode.as_str()]
    };
    for mode in modes {
        let mut captures = HashMap::new();
        let mut targets = HashMap::new();
        let mut cpu = CpuRenderer::new(RenderOptions::default());
        run_batch(
            &backend,
            &page,
            mode,
            &tiles,
            dpi,
            &mut captures,
            &mut targets,
            &mut cpu,
            &page_scene,
        )?;

        let mut start_total = Duration::ZERO;
        let mut wait_total = Duration::ZERO;
        for _ in 0..repeats {
            let timings = run_batch(
                &backend,
                &page,
                mode,
                &tiles,
                dpi,
                &mut captures,
                &mut targets,
                &mut cpu,
                &page_scene,
            )?;
            start_total += timings.start;
            wait_total += timings.wait;
        }
        let total_count = (tiles.len() * repeats).max(1) as f64;
        let total_ms = (start_total + wait_total).as_secs_f64() * 1000.0;
        println!(
            "page {page_index} {width}x{height} @ {dpi} dpi, mode={mode}, {} tile(s) x {repeats}: {total_ms:.2} ms ({:.2} ms/tile), start {:.2} ms/tile, wait {:.2} ms/tile, backend init {init_ms:.2} ms",
            tiles.len(),
            total_ms / total_count,
            start_total.as_secs_f64() * 1000.0 / total_count,
            wait_total.as_secs_f64() * 1000.0 / total_count,
        );
    }
    Ok(())
}
