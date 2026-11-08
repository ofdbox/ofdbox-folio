//! Compares hayro-syntax page renders against pre-rendered reference PNGs.
//!
//! cargo run -p ofdbox-folio-pdf --features hayro-syntax --example pdf_reference_compare -- <pdf-dir> <reference-dir>
//!
//! Reference files are named `<relative-path-with-__>__p<index>.png`, e.g.
//! `001-trivial__minimal-document.pdf__p0.png`.

#[cfg(feature = "hayro-syntax")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ofdbox_folio_ir::DocumentSource;
    use ofdbox_folio_pdf::hayro::HayroPdfDocument;
    use ofdbox_folio_render::{CpuRenderer, RasterTarget};
    use std::path::{Path, PathBuf};

    fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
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

    fn decode_reference(path: &Path) -> Result<(u32, u32, Vec<u8>), Box<dyn std::error::Error>> {
        let file = std::fs::File::open(path)?;
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info()?;
        let size = reader
            .output_buffer_size()
            .ok_or("PNG output size unknown")?;
        let mut buffer = vec![0; size];
        let info = reader.next_frame(&mut buffer)?;
        let rgba = match info.color_type {
            png::ColorType::Rgba => buffer[..info.buffer_size()].to_vec(),
            png::ColorType::Rgb => buffer[..info.buffer_size()]
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
                .collect(),
            png::ColorType::Grayscale => buffer[..info.buffer_size()]
                .iter()
                .flat_map(|value| [*value, *value, *value, 255])
                .collect(),
            png::ColorType::GrayscaleAlpha => buffer[..info.buffer_size()]
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
                .collect(),
            png::ColorType::Indexed => {
                return Err("indexed reference PNG is not supported".into());
            }
        };
        Ok((info.width, info.height, rgba))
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

    let args: Vec<String> = std::env::args().collect();
    let pdf_root = Path::new(args.get(1).expect("usage: <pdf-dir> <reference-dir>"));
    let reference_root = Path::new(args.get(2).expect("usage: <pdf-dir> <reference-dir>"));
    let mut files = Vec::new();
    collect(pdf_root, &mut files);
    files.sort();
    println!("file\tpage\tref_px\thayro_px\tmean_diff\tchanged_pct\tstatus");
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut missing = 0usize;
    let mut diffs = Vec::new();
    for path in files {
        let relative = path
            .strip_prefix(pdf_root)?
            .to_string_lossy()
            .replace('\\', "__");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed += 1;
                println!("{relative}\t-\t-\t-\t-\t-\tread:{error}");
                continue;
            }
        };
        let mut document = match HayroPdfDocument::open_bytes(bytes) {
            Ok(document) => document,
            Err(error) => {
                failed += 1;
                println!("{relative}\t-\t-\t-\t-\t-\topen:{error}");
                continue;
            }
        };
        let page_count = document.info().page_count;
        for page_index in 0..page_count {
            let reference_path = reference_root.join(format!("{relative}__p{page_index}.png"));
            let reference = match decode_reference(&reference_path) {
                Ok(reference) => reference,
                Err(_) => {
                    missing += 1;
                    println!("{relative}\t{page_index}\t-\t-\t-\t-\tmissing");
                    continue;
                }
            };
            let page = match document.load_page(page_index) {
                Ok(page) => page,
                Err(error) => {
                    failed += 1;
                    println!("{relative}\t{page_index}\t-\t-\t-\t-\tpage:{error}");
                    continue;
                }
            };
            let mut target = match RasterTarget::from_size(page.content.size, 96.0) {
                Ok(target) => target,
                Err(error) => {
                    failed += 1;
                    println!("{relative}\t{page_index}\t-\t-\t-\t-\ttarget:{error}");
                    continue;
                }
            };
            let mut renderer = CpuRenderer::with_defaults();
            if let Err(error) = renderer.render_scene(&page.content, &mut target) {
                failed += 1;
                println!("{relative}\t{page_index}\t-\t-\t-\t-\trender:{error}");
                continue;
            }
            let (mean, changed) = diff(
                &reference.2,
                reference.0,
                reference.1,
                target.data(),
                u32::from(target.width()),
                u32::from(target.height()),
            );
            if mean.is_finite() {
                diffs.push(mean);
            }
            ok += 1;
            println!(
                "{relative}\t{page_index}\t{}x{}\t{}x{}\t{mean:.2}\t{changed:.2}\tok",
                reference.0,
                reference.1,
                target.width(),
                target.height()
            );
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
        "summary: pages={ok} failed={failed} missing={missing} mean={mean:.2}% median={median:.2}% p90={p90:.2}% worst={worst:.2}%"
    );
    Ok(())
}

#[cfg(not(feature = "hayro-syntax"))]
fn main() {
    eprintln!("enable the hayro-syntax feature");
}
