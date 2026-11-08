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
use hayro_syntax::Pdf;
use kurbo::{Affine, BezPath, Rect};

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
    fn GetProcessMemoryInfo(
        process: isize,
        counters: *mut ProcessMemoryCounters,
        size: u32,
    ) -> i32;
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

fn run_syntax(
    bytes: Vec<u8>,
    raw_pages: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let file_mb = bytes.len() as f64 / (1024.0 * 1024.0);
    report("before-open");
    let start = Instant::now();
    let pdf = Pdf::new(Arc::new(bytes)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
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
    let pdf = Pdf::new(Arc::new(mmap)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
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
    println!("first page stream {stream_len}B in {:?}", stream_start.elapsed());
    report("after-first-stream");
    drop(pdf);
    report("after-drop");
    Ok(())
}

fn run_lopdf(
    bytes: Vec<u8>,
    raw_pages: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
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

    let pdf = Pdf::new(Arc::new(bytes)).map_err(|error| std::io::Error::other(format!("{error:?}")))?;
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
        println!("page {index}: render={render_time:?}, png={}B -> {path}", png.len());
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
    println!("file\tbytes\thayro_pages\tlopdf_pages\thayro_open_ms\tinterpret_ms\tglyphs\tpaths\timages\terrors");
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
    if mode == "mmap" {
        return run_mmap(path, raw_pages);
    }

    let bytes = std::fs::read(path)?;
    let file_mb = bytes.len() as f64 / (1024.0 * 1024.0);
    report(&format!("after-read-{file_mb:.1}MB"));

    match mode {
        "lopdf" => run_lopdf(bytes, raw_pages),
        "syntax" => run_syntax(bytes, raw_pages),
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
