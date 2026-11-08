//! Renders each PDF page with both backends and compares the resulting pixels.
//!
//! cargo run -p ofdbox-folio-pdf --features hayro-syntax --example pdf_visual_compare -- <dir> [pages|all] [out-dir]
//!
//! The lopdf backend is only a baseline, not ground truth: it renders some
//! Indexed/grayscale images blank, so a large difference can be a lopdf bug
//! rather than a hayro-syntax bug. Verify outliers against a reference viewer.

#[cfg(feature = "hayro-syntax")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ofdbox_folio_ir::DocumentSource;
    use ofdbox_folio_pdf::hayro::HayroPdfDocument;
    use ofdbox_folio_pdf::{PdfDocument, PdfReadOptions};
    use ofdbox_folio_render::{CpuRenderer, RasterTarget};
    use std::path::Path;

    fn collect(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, files);
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            {
                files.push(path);
            }
        }
    }

    fn render(page: &ofdbox_folio_ir::Page) -> Result<RasterTarget, Box<dyn std::error::Error>> {
        let mut target = RasterTarget::from_size(page.content.size, 96.0)?;
        let mut renderer = CpuRenderer::with_defaults();
        renderer.render_scene(&page.content, &mut target)?;
        Ok(target)
    }

    fn diff(a: &[u8], aw: u32, ah: u32, b: &[u8], bw: u32, bh: u32) -> (f64, f64) {
        let width = aw.min(bw) as usize;
        let height = ah.min(bh) as usize;
        if width == 0 || height == 0 {
            return (f64::NAN, f64::NAN);
        }
        let mut total = 0u64;
        let mut count = 0u64;
        let mut changed = 0u64;
        for row in 0..height {
            let a_start = row * aw as usize * 4;
            let b_start = row * bw as usize * 4;
            for column in 0..width {
                let mut pixel_changed = false;
                for channel in 0..4 {
                    let av = a[a_start + column * 4 + channel];
                    let bv = b[b_start + column * 4 + channel];
                    let delta = av.abs_diff(bv);
                    total += u64::from(delta);
                    count += 1;
                    if delta > 16 {
                        pixel_changed = true;
                    }
                }
                if pixel_changed {
                    changed += 1;
                }
            }
        }
        (
            total as f64 / (count as f64 * 255.0) * 100.0,
            changed as f64 / (width * height) as f64 * 100.0,
        )
    }

    fn save_png(path: &Path, target: &RasterTarget) -> Result<(), Box<dyn std::error::Error>> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(
                &mut out,
                u32::from(target.width()),
                u32::from(target.height()),
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(target.data())?;
        }
        std::fs::write(path, out)?;
        Ok(())
    }

    let args: Vec<String> = std::env::args().collect();
    let directory = args
        .get(1)
        .expect("usage: pdf_visual_compare <dir> [pages|all] [out-dir]");
    let page_spec = args.get(2).map(String::as_str).unwrap_or("0");
    let output = args.get(3).map(std::path::PathBuf::from);
    if let Some(output) = &output {
        std::fs::create_dir_all(output)?;
    }
    let mut files = Vec::new();
    let root = Path::new(directory);
    if root.is_file() {
        files.push(root.to_path_buf());
    } else {
        collect(root, &mut files);
        files.sort();
    }
    println!("file\tpage\tlopdf_px\thayro_px\tmean_diff\tchanged_pct\tstatus");
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut diffs = Vec::new();
    for (file_index, path) in files.iter().enumerate() {
        let name = path.display().to_string();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed += 1;
                println!("{name}\t-\t-\t-\t-\t-\tread:{error}");
                continue;
            }
        };
        let mut lopdf = match PdfDocument::open_bytes(bytes.clone(), PdfReadOptions::default()) {
            Ok(document) => document,
            Err(error) => {
                failed += 1;
                println!("{name}\t-\t-\t-\t-\t-\tlopdf:{error}");
                continue;
            }
        };
        let mut hayro = match HayroPdfDocument::open_bytes(bytes) {
            Ok(document) => document,
            Err(error) => {
                failed += 1;
                println!("{name}\t-\t-\t-\t-\t-\thayro:{error}");
                continue;
            }
        };
        if lopdf.info().page_count != hayro.info().page_count {
            failed += 1;
            println!(
                "{name}\t-\t-\t-\t-\t-\tpages:{}!={}",
                lopdf.info().page_count,
                hayro.info().page_count
            );
            continue;
        }
        let page_count = hayro.info().page_count;
        let pages: Vec<usize> = if page_spec.eq_ignore_ascii_case("all") {
            (0..page_count).collect()
        } else {
            page_spec
                .split(',')
                .filter_map(|value| value.trim().parse::<usize>().ok())
                .filter(|page| *page < page_count)
                .collect()
        };
        for page_index in pages {
            let lopdf_page = lopdf.load_page(page_index);
            let hayro_page = hayro.load_page(page_index);
            let (lopdf_page, hayro_page) = match (lopdf_page, hayro_page) {
                (Ok(lopdf_page), Ok(hayro_page)) => (lopdf_page, hayro_page),
                (lopdf_page, hayro_page) => {
                    failed += 1;
                    let error = match (lopdf_page, hayro_page) {
                        (Err(error), _) => format!("lopdf page: {error}"),
                        (_, Err(error)) => format!("hayro page: {error}"),
                        _ => "page error".to_owned(),
                    };
                    println!("{name}\t{page_index}\t-\t-\t-\t-\t{error}");
                    continue;
                }
            };
            let lopdf_target = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render(&lopdf_page)
            })) {
                Ok(Ok(target)) => target,
                Ok(Err(error)) => {
                    failed += 1;
                    println!("{name}\t{page_index}\t-\t-\t-\t-\tlopdf render: {error}");
                    continue;
                }
                Err(_) => {
                    failed += 1;
                    println!("{name}\t{page_index}\t-\t-\t-\t-\tlopdf render panic");
                    continue;
                }
            };
            let hayro_target = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render(&hayro_page)
            })) {
                Ok(Ok(target)) => target,
                Ok(Err(error)) => {
                    failed += 1;
                    println!("{name}\t{page_index}\t-\t-\t-\t-\thayro render: {error}");
                    continue;
                }
                Err(_) => {
                    failed += 1;
                    println!("{name}\t{page_index}\t-\t-\t-\t-\thayro render panic");
                    continue;
                }
            };
            let (mean, changed) = diff(
                lopdf_target.data(),
                u32::from(lopdf_target.width()),
                u32::from(lopdf_target.height()),
                hayro_target.data(),
                u32::from(hayro_target.width()),
                u32::from(hayro_target.height()),
            );
            if mean.is_finite() {
                diffs.push(mean);
            }
            ok += 1;
            println!(
                "{name}\t{page_index}\t{}x{}\t{}x{}\t{mean:.2}\t{changed:.2}\tok",
                lopdf_target.width(),
                lopdf_target.height(),
                hayro_target.width(),
                hayro_target.height()
            );
            if let Some(output) = &output {
                let stem = format!("{file_index:03}-p{page_index}");
                save_png(&output.join(format!("{stem}-lopdf.png")), &lopdf_target)?;
                save_png(&output.join(format!("{stem}-hayro.png")), &hayro_target)?;
            }
        }
    }
    let mut sorted = diffs.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean = if sorted.is_empty() {
        f64::NAN
    } else {
        sorted.iter().sum::<f64>() / sorted.len() as f64
    };
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(f64::NAN);
    let p90 = sorted
        .get(sorted.len().saturating_mul(9) / 10)
        .copied()
        .unwrap_or(f64::NAN);
    let worst = sorted.last().copied().unwrap_or(f64::NAN);
    eprintln!(
        "summary: pages={ok} failed={failed} mean={mean:.2}% median={median:.2}% p90={p90:.2}% worst={worst:.2}%"
    );
    Ok(())
}

#[cfg(not(feature = "hayro-syntax"))]
fn main() {
    eprintln!("enable the hayro-syntax feature");
}
