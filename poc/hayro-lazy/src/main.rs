//! PoC: measure hayro-syntax / hayro-interpret against lopdf on a real PDF.
//!
//! Usage:
//!   cargo run --release -- <file.pdf> [mode] [pages]
//!
//!   mode  = syntax (default) | mmap | lopdf | render
//!   pages = comma separated page indexes, e.g. 0,1,2,100,800,1600
//!
//! The tool prints Working Set / commit before and after each step and the time
//! spent opening, decoding page streams and interpreting pages.

use std::sync::Arc;
use std::time::Instant;

use hayro_interpret::font::GlyphRun;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
mod bridge;

use hayro_syntax::Pdf;
use kurbo::{Affine, BezPath, Rect};
use ofdbox_folio_render::{CpuRenderer, RasterTarget};

#[cfg(windows)]
#[repr(C)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[cfg(windows)]
#[link(name = "psapi")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCounters, size: u32)
    -> i32;
}

fn memory() -> (f64, f64) {
    #[cfg(windows)]
    {
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        // SAFETY: `counters` is a repr(C) struct with the size the API expects.
        let ok = unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                std::mem::size_of::<ProcessMemoryCounters>() as u32,
            )
        };
        if ok != 0 {
            return (
                counters.working_set_size as f64 / (1024.0 * 1024.0),
                counters.pagefile_usage as f64 / (1024.0 * 1024.0),
            );
        }
    }
    (0.0, 0.0)
}

fn report(label: &str) {
    let (working_set, commit) = memory();
    println!("{label}: ws={working_set:.1}MB commit={commit:.1}MB");
}

#[derive(Default)]
struct StatsDevice {
    paths: usize,
    path_segments: usize,
    glyph_runs: usize,
    glyphs: usize,
    images: usize,
    clips: usize,
    groups: usize,
}

impl<'a> Device<'a> for StatsDevice {
    fn draw_path(&mut self, path: &BezPath, _props: DrawProps<'a>, _draw_mode: &DrawMode) {
        self.paths += 1;
        self.path_segments += path.elements().len();
    }

    fn push_clip_path(&mut self, _clip_path: &ClipPath) {
        self.clips += 1;
    }

    fn push_transparency_group(
        &mut self,
        _opacity: f32,
        _mask: Option<SoftMask<'a>>,
        _blend_mode: BlendMode,
    ) {
        self.groups += 1;
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        _props: DrawProps<'a>,
        _draw_mode: &DrawMode,
    ) {
        self.glyph_runs += 1;
        self.glyphs += glyph_run.glyphs().len();
    }

    fn draw_image(&mut self, _image: Image<'a, '_>, _props: ImageDrawProps<'a>) {
        self.images += 1;
    }

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}
}

fn parse_pages(raw: Option<&str>, page_count: usize) -> Vec<usize> {
    let raw = raw.unwrap_or("0,1,2,100,800,1600");
    let mut pages: Vec<usize> = raw
        .split(',')
        .filter_map(|value| value.trim().parse::<usize>().ok())
        .filter(|page| *page < page_count)
        .collect();
    pages.sort_unstable();
    pages.dedup();
    pages
}

fn run_syntax(bytes: Vec<u8>, raw_pages: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let file_mb = bytes.len() as f64 / (1024.0 * 1024.0);
    report("before-open");
    let start = Instant::now();
    let pdf =
        Pdf::new(Arc::new(bytes)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    println!(
        "hayro-syntax open: {file_mb:.1}MB file, {} pages in {:?}",
        pdf.pages().len(),
        start.elapsed()
    );
    report("after-open");
    let pages = parse_pages(raw_pages, pdf.pages().len());

    let cache = InterpreterCache::new();
    for index in pages {
        let page = &pdf.pages()[index];
        let (width, height) = page.render_dimensions();
        let stream_start = Instant::now();
        let stream_len = page.page_stream().map(|stream| stream.len()).unwrap_or(0);
        let stream_time = stream_start.elapsed();

        let bbox = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let mut context = Context::new(
            Affine::IDENTITY,
            bbox,
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut device = StatsDevice::default();
        let interpret_start = Instant::now();
        interpret_page(page, &mut context, &mut device);
        let interpret_time = interpret_start.elapsed();
        report(&format!("after-page-{index}"));
        println!(
            "page {index}: {width:.1}x{height:.1}, stream={stream_len}B/{stream_time:?}, \
             interpret={interpret_time:?}, paths={} segments={} glyph_runs={} glyphs={} \
             images={} clips={} groups={}",
            device.paths,
            device.path_segments,
            device.glyph_runs,
            device.glyphs,
            device.images,
            device.clips,
            device.groups
        );
    }

    drop(pdf);
    report("after-drop");
    Ok(())
}

fn run_mmap(path: &str, raw_pages: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let file = std::fs::File::open(path)?;
    // SAFETY: the file is only read for the lifetime of the mapping.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };
    report("before-mmap-open");
    let start = Instant::now();
    let pdf =
        Pdf::new(Arc::new(mmap)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    println!(
        "hayro-syntax mmap open: {} pages in {:?}",
        pdf.pages().len(),
        start.elapsed()
    );
    report("after-mmap-open");
    let pages = parse_pages(raw_pages, pdf.pages().len());
    let index = pages.first().copied().unwrap_or(0);
    let page = &pdf.pages()[index];
    let stream_start = Instant::now();
    let stream_len = page.page_stream().map(|stream| stream.len()).unwrap_or(0);
    println!(
        "first page stream {stream_len}B in {:?}",
        stream_start.elapsed()
    );
    report("after-first-stream");
    drop(pdf);
    report("after-drop");
    Ok(())
}

fn run_lopdf(bytes: Vec<u8>, raw_pages: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    report("before-load");
    let start = Instant::now();
    let document = lopdf::Document::load_mem(&bytes)?;
    println!(
        "lopdf open: {} pages in {:?}",
        document.get_pages().len(),
        start.elapsed()
    );
    report("after-load");
    let pages = parse_pages(raw_pages, document.get_pages().len());
    for index in pages {
        let pg = document.get_pages();
        let Some(object_id) = pg.get(&((index + 1) as u32)) else {
            continue;
        };
        let start = Instant::now();
        let contents = document.get_page_contents(*object_id);
        println!(
            "page {index}: {} content streams in {:?}",
            contents.len(),
            start.elapsed()
        );
    }
    drop(document);
    report("after-drop");
    Ok(())
}

fn run_render(
    bytes: Vec<u8>,
    raw_pages: Option<&str>,
    output: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use hayro::{PixmapSettings, RenderCache, RenderSettings};
    use hayro_interpret::InterpreterSettings;

    let pdf =
        Pdf::new(Arc::new(bytes)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    let cache = RenderCache::new();
    let interpreter = InterpreterSettings::default();
    let settings = RenderSettings::default();
    let pixmap_settings = PixmapSettings {
        x_scale: 1.0,
        y_scale: 1.0,
        ..PixmapSettings::default()
    };
    let pages = parse_pages(raw_pages, pdf.pages().len());
    std::fs::create_dir_all(output)?;
    for index in pages {
        let page = &pdf.pages()[index];
        let start = Instant::now();
        let pixmap = hayro::render(page, &cache, &interpreter, &settings, &pixmap_settings);
        let render_time = start.elapsed();
        let png = pixmap.into_png()?;
        let path = format!("{output}/hayro-page-{index}.png");
        std::fs::write(&path, &png)?;
        println!(
            "page {index}: render={render_time:?}, png={}B -> {path}",
            png.len()
        );
    }
    report("after-render");
    Ok(())
}

fn collect_pdfs(directory: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_pdfs(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            files.push(path);
        }
    }
}

fn run_batch(directory: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    collect_pdfs(std::path::Path::new(directory), &mut files);
    files.sort();
    println!(
        "file\tbytes\thayro_pages\tlopdf_pages\thayro_open_ms\tinterpret_ms\tglyphs\tpaths\timages\terrors"
    );
    let (mut hayro_ok, mut hayro_fail, mut mismatched) = (0usize, 0usize, 0usize);
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let size = bytes.len();
        let file = path.display().to_string();
        let lopdf_pages = lopdf::Document::load_mem(&bytes)
            .map(|document| document.get_pages().len().to_string())
            .unwrap_or_else(|error| format!("ERR:{error:?}"));
        let start = Instant::now();
        let hayro = Pdf::new(Arc::new(bytes));
        let open_ms = start.elapsed().as_secs_f64() * 1000.0;
        match hayro {
            Ok(pdf) => {
                hayro_ok += 1;
                let pages = pdf.pages().len();
                if lopdf_pages.parse::<usize>().ok() != Some(pages) {
                    mismatched += 1;
                }
                let mut errors = String::new();
                let (interpret_ms, glyphs, paths, images) = if pages > 0 {
                    let page = &pdf.pages()[0];
                    let (width, height) = page.render_dimensions();
                    let cache = InterpreterCache::new();
                    let bbox = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
                    let mut context = Context::new(
                        Affine::IDENTITY,
                        bbox,
                        &cache,
                        page.xref(),
                        InterpreterSettings::default(),
                    );
                    let mut device = StatsDevice::default();
                    let start = Instant::now();
                    interpret_page(page, &mut context, &mut device);
                    (
                        start.elapsed().as_secs_f64() * 1000.0,
                        device.glyphs,
                        device.paths,
                        device.images,
                    )
                } else {
                    (0.0, 0, 0, 0)
                };
                if !errors.is_empty() {
                    errors.push(',');
                }
                println!(
                    "{file}\t{size}\t{pages}\t{lopdf_pages}\t{open_ms:.1}\t{interpret_ms:.1}\t{glyphs}\t{paths}\t{images}\t{errors}"
                );
            }
            Err(error) => {
                hayro_fail += 1;
                println!("{file}\t{size}\tERR:{error:?}\t{lopdf_pages}\tERR\t0\t0\t0\t0\thayro");
            }
        }
    }
    eprintln!(
        "summary: hayro_ok={hayro_ok} hayro_fail={hayro_fail} page_count_mismatch={mismatched}"
    );
    Ok(())
}

fn write_png(
    path: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return f64::NAN;
    }
    let total: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    total as f64 / (a.len() as f64 * 255.0) * 100.0
}

fn mean_abs_diff_crop(
    a: &[u8],
    a_width: u32,
    a_height: u32,
    b: &[u8],
    b_width: u32,
    b_height: u32,
) -> f64 {
    let width = a_width.min(b_width) as usize;
    let height = a_height.min(b_height) as usize;
    if width == 0 || height == 0 {
        return f64::NAN;
    }
    let mut total = 0u64;
    let mut count = 0u64;
    for row in 0..height {
        let a_start = row * a_width as usize * 4;
        let b_start = row * b_width as usize * 4;
        for column in 0..width {
            let a_pixel = a_start + column * 4;
            let b_pixel = b_start + column * 4;
            for channel in 0..4 {
                total += u64::from(a[a_pixel + channel].abs_diff(b[b_pixel + channel]));
                count += 1;
            }
        }
    }
    total as f64 / (count as f64 * 255.0) * 100.0
}

fn decode_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), Box<dyn std::error::Error>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::EXPAND);
    let mut reader = decoder.read_info()?;
    let mut buffer = vec![0; reader.output_buffer_size().ok_or("png output size")?];
    let info = reader.next_frame(&mut buffer)?;
    buffer.truncate(info.buffer_size());
    if info.color_type != png::ColorType::Rgba {
        return Err("expected RGBA png".into());
    }
    Ok((info.width, info.height, buffer))
}

fn run_bridge(
    bytes: Vec<u8>,
    raw_pages: Option<&str>,
    output: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use hayro::{PixmapSettings, RenderCache, RenderSettings};
    use hayro_interpret::InterpreterSettings;

    let pdf =
        Pdf::new(Arc::new(bytes)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    let cache = hayro_interpret::InterpreterCache::new();
    let render_cache = RenderCache::new();
    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let scale = 96.0 / 72.0;
    let pixmap_settings = PixmapSettings {
        x_scale: scale as f32,
        y_scale: scale as f32,
        bg_color: color::AlphaColor::<color::Srgb>::new([1.0, 1.0, 1.0, 1.0]),
    };
    let pages = parse_pages(raw_pages, pdf.pages().len());
    std::fs::create_dir_all(output)?;

    for index in pages {
        let page = &pdf.pages()[index];
        let build_start = Instant::now();
        let (scene, stats) = bridge::build_scene(page, &cache);
        let build_time = build_start.elapsed();

        let mut target = RasterTarget::from_size(scene.size, 96.0)?;
        let mut renderer = CpuRenderer::with_defaults();
        let render_start = Instant::now();
        renderer.render_scene(&scene, &mut target)?;
        let render_time = render_start.elapsed();
        let folio_path = format!("{output}/bridge-page-{index}.png");
        write_png(
            &folio_path,
            u32::from(target.width()),
            u32::from(target.height()),
            target.data(),
        )?;

        let reference = hayro::render(
            page,
            &render_cache,
            &interpreter_settings,
            &render_settings,
            &pixmap_settings,
        );
        let reference_png = reference.into_png()?;
        let reference_path = format!("{output}/reference-page-{index}.png");
        std::fs::write(&reference_path, &reference_png)?;
        let (reference_width, reference_height, reference_rgba) = decode_png(&reference_png)?;
        let diff = mean_abs_diff_crop(
            target.data(),
            u32::from(target.width()),
            u32::from(target.height()),
            &reference_rgba,
            reference_width,
            reference_height,
        );
        println!(
            "page {index}: build={build_time:?} render={render_time:?} size={}x{} \
             paths={} glyphs={} images={} clips={} groups={} type3={} patterns={} masks={} blends={} \
             diff={diff:.2}%",
            target.width(),
            target.height(),
            stats.paths,
            stats.glyphs,
            stats.images,
            stats.clips,
            stats.groups,
            stats.unsupported_type3,
            stats.unsupported_patterns,
            stats.unsupported_masks,
            stats.unsupported_blends,
        );
    }
    report("after-bridge");
    Ok(())
}

fn render_reference<'a>(
    page: &'a hayro_syntax::page::Page<'a>,
    cache: &'a hayro::RenderCache<'a>,
    scale: f64,
) -> Result<(u32, u32, Vec<u8>), Box<dyn std::error::Error>> {
    use hayro::{PixmapSettings, RenderSettings};
    use hayro_interpret::InterpreterSettings;

    let pixmap = hayro::render(
        page,
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &PixmapSettings {
            x_scale: scale as f32,
            y_scale: scale as f32,
            bg_color: color::AlphaColor::<color::Srgb>::new([1.0, 1.0, 1.0, 1.0]),
        },
    );
    let png = pixmap.into_png()?;
    decode_png(&png)
}

fn run_bridge_batch(directory: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    collect_pdfs(std::path::Path::new(directory), &mut files);
    files.sort();
    println!(
        "file\tbytes\thayro_pages\tlopdf_pages\tbuild_ms\trender_ms\tpaths\tglyphs\timages\tclips\tdiff\terrors"
    );
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut diffs: Vec<f64> = Vec::new();
    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let size = bytes.len();
        let file = path.display().to_string();
        let lopdf_pages = lopdf::Document::load_mem(&bytes)
            .map(|document| document.get_pages().len().to_string())
            .unwrap_or_else(|error| format!("ERR:{error:?}"));
        let pdf = match Pdf::new(Arc::new(bytes)) {
            Ok(pdf) => pdf,
            Err(error) => {
                failed += 1;
                println!(
                    "{file}\t{size}\tERR:{error:?}\t{lopdf_pages}\t0\t0\t0\t0\t0\t0\tNaN\thayro"
                );
                continue;
            }
        };
        let pages = pdf.pages().len();
        let mut errors = String::new();
        let (build_ms, render_ms, paths, glyphs, images, clips, diff) = if pages > 0 {
            let page = &pdf.pages()[0];
            let cache = hayro_interpret::InterpreterCache::new();
            let start = Instant::now();
            let (scene, stats) = bridge::build_scene(page, &cache);
            let build_ms = start.elapsed().as_secs_f64() * 1000.0;
            let mut target = RasterTarget::from_size(scene.size, 96.0)?;
            let mut renderer = CpuRenderer::with_defaults();
            let start = Instant::now();
            renderer.render_scene(&scene, &mut target)?;
            let render_ms = start.elapsed().as_secs_f64() * 1000.0;
            let diff = match render_reference(page, &hayro::RenderCache::new(), 96.0 / 72.0) {
                Ok((rw, rh, rr)) => mean_abs_diff_crop(
                    target.data(),
                    u32::from(target.width()),
                    u32::from(target.height()),
                    &rr,
                    rw,
                    rh,
                ),
                Err(error) => {
                    errors = format!("reference:{error}");
                    f64::NAN
                }
            };
            (
                build_ms,
                render_ms,
                stats.paths,
                stats.glyphs,
                stats.images,
                stats.clips,
                diff,
            )
        } else {
            (0.0, 0.0, 0, 0, 0, 0, f64::NAN)
        };
        if diff.is_finite() {
            diffs.push(diff);
        }
        ok += 1;
        println!(
            "{file}\t{size}\t{pages}\t{lopdf_pages}\t{build_ms:.1}\t{render_ms:.1}\t{paths}\t{glyphs}\t{images}\t{clips}\t{diff:.2}\t{errors}"
        );
    }
    let mean = if diffs.is_empty() {
        f64::NAN
    } else {
        diffs.iter().sum::<f64>() / diffs.len() as f64
    };
    let worst = diffs.iter().copied().fold(f64::MIN, f64::max);
    eprintln!(
        "bridge summary: ok={ok} failed={failed} mean_diff={mean:.2}% worst_diff={worst:.2}% samples={}",
        diffs.len()
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: hayro-lazy-poc <file.pdf> [syntax|mmap|lopdf|render] [pages]");
        std::process::exit(2);
    };
    let mode = args.get(2).map(String::as_str).unwrap_or("syntax");
    let raw_pages = args.get(3);

    report("baseline");
    let raw_pages = raw_pages.map(String::as_str);

    if mode == "batch" {
        return run_batch(path);
    }
    if mode == "bridge-batch" {
        return run_bridge_batch(path);
    }
    if mode == "mmap" {
        return run_mmap(path, raw_pages);
    }

    let bytes = std::fs::read(path)?;
    let file_mb = bytes.len() as f64 / (1024.0 * 1024.0);
    report(&format!("after-read-{file_mb:.1}MB"));

    match mode {
        "lopdf" => run_lopdf(bytes, raw_pages),
        "syntax" => run_syntax(bytes, raw_pages),
        "bridge" => {
            let output = args.get(4).map(String::as_str).unwrap_or("hayro-bridge");
            run_bridge(bytes, raw_pages, output)
        }
        "render" => {
            let output = args.get(4).map(String::as_str).unwrap_or("hayro-render");
            run_render(bytes, raw_pages, output)
        }
        other => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    }
}
