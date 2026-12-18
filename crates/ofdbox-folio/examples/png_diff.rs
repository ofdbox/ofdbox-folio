//! Compares two directories of PNG renders page by page.
//!
//! ```text
//! cargo run -p ofdbox-folio --example png_diff -- ours/ theirs/ [width]
//! ```
//!
//! Pages are matched by the number in the file name (`...-001.png`), scaled to a
//! common width, and scored with the mean absolute error over RGB plus the share
//! of pixels that are ink in exactly one of the two. Prints one CSV line per
//! page, then the worst pages, so the largest rendering differences surface
//! first.

use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// Decoded image: RGB8 pixels.
struct Image {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 3]>,
}

fn load(path: &Path) -> Result<Image, Box<dyn std::error::Error>> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    // Expand palettes and 16-bit samples so every render lands in RGB8 or RGBA8.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let mut buffer = vec![0; reader.output_buffer_size().ok_or("image too large")?];
    let info = reader.next_frame(&mut buffer)?;
    let bytes = &buffer[..info.buffer_size()];
    let mut pixels = Vec::with_capacity((info.width * info.height) as usize);
    match info.color_type {
        png::ColorType::Rgba => {
            for chunk in bytes.as_chunks::<4>().0 {
                // Composite over white so a transparent background compares as paper.
                let alpha = u32::from(chunk[3]);
                let blend =
                    |value: u8| ((u32::from(value) * alpha + 255 * (255 - alpha)) / 255) as u8;
                pixels.push([blend(chunk[0]), blend(chunk[1]), blend(chunk[2])]);
            }
        }
        png::ColorType::Rgb => {
            for chunk in bytes.as_chunks::<3>().0 {
                pixels.push([chunk[0], chunk[1], chunk[2]]);
            }
        }
        png::ColorType::Grayscale => {
            for value in bytes.iter() {
                pixels.push([*value, *value, *value]);
            }
        }
        other => return Err(format!("unsupported colour type {other:?}").into()),
    }
    Ok(Image {
        width: info.width,
        height: info.height,
        pixels,
    })
}

/// Box-filter the image down to `width` pixels wide.
fn resize(image: &Image, width: u32) -> Image {
    if image.width <= width {
        return Image {
            width: image.width,
            height: image.height,
            pixels: image.pixels.clone(),
        };
    }
    let scale = image.width as f64 / width as f64;
    let height = ((image.height as f64) / scale).round().max(1.0) as u32;
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        let top = (y as f64 * scale) as u32;
        let bottom = (((y + 1) as f64 * scale).ceil() as u32)
            .max(top + 1)
            .min(image.height);
        for x in 0..width {
            let left = (x as f64 * scale) as u32;
            let right = (((x + 1) as f64 * scale).ceil() as u32)
                .max(left + 1)
                .min(image.width);
            let mut sum = [0_u32; 3];
            let mut count = 0_u32;
            for sy in top..bottom {
                for sx in left..right {
                    let index = (sy * image.width + sx) as usize;
                    let pixel = image.pixels[index];
                    sum[0] += u32::from(pixel[0]);
                    sum[1] += u32::from(pixel[1]);
                    sum[2] += u32::from(pixel[2]);
                    count += 1;
                }
            }
            let count = count.max(1);
            pixels.push([
                (sum[0] / count) as u8,
                (sum[1] / count) as u8,
                (sum[2] / count) as u8,
            ]);
        }
    }
    Image {
        width,
        height,
        pixels,
    }
}

fn is_ink(pixel: [u8; 3]) -> bool {
    let luminance =
        (u32::from(pixel[0]) * 299 + u32::from(pixel[1]) * 587 + u32::from(pixel[2]) * 114) / 1000;
    luminance < 200
}

/// Collect `...-NNN.png` renders from one directory into the page map.
fn collect_pages(
    directory: &str,
    slot: usize,
    pages: &mut BTreeMap<u32, (Option<String>, Option<String>)>,
) -> Result<(), Box<dyn std::error::Error>> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "png") {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let page = name
            .rsplit(['-', '_'])
            .next()
            .and_then(|tail| tail.trim_end_matches(".png").parse::<u32>().ok())
            .unwrap_or(0);
        let target = pages.entry(page).or_default();
        if slot == 0 {
            target.0 = Some(name);
        } else {
            target.1 = Some(name);
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let ours = args.next().ok_or("missing our render directory")?;
    let theirs = args
        .next()
        .ok_or("missing the reference render directory")?;
    let width: u32 = args
        .next()
        .map(|value| value.parse::<u32>())
        .transpose()?
        .unwrap_or(600);

    let mut pages: BTreeMap<u32, (Option<String>, Option<String>)> = BTreeMap::new();
    collect_pages(&ours, 0, &mut pages)?;
    collect_pages(&theirs, 1, &mut pages)?;

    println!("page\tmae\tink_only_ours\tink_only_theirs\tsize");
    let mut scores: Vec<(u32, f64, f64, f64)> = Vec::new();
    for (page, (ours_name, theirs_name)) in &pages {
        let (Some(ours_name), Some(theirs_name)) = (ours_name, theirs_name) else {
            println!("{page}\tmissing\t\t\t");
            continue;
        };
        let a = resize(&load(&Path::new(&ours).join(ours_name))?, width);
        let b = resize(&load(&Path::new(&theirs).join(theirs_name))?, width);
        let height = a.height.min(b.height);
        let mut error = 0.0_f64;
        let mut ink_a = 0_usize;
        let mut ink_b = 0_usize;
        let mut both = 0_usize;
        for y in 0..height {
            for x in 0..a.width.min(b.width) {
                let pa = a.pixels[(y * a.width + x) as usize];
                let pb = b.pixels[(y * b.width + x) as usize];
                for channel in 0..3 {
                    error += f64::abs(f64::from(pa[channel]) - f64::from(pb[channel]));
                }
                let ia = is_ink(pa);
                let ib = is_ink(pb);
                if ia {
                    ink_a += 1;
                }
                if ib {
                    ink_b += 1;
                }
                if ia && ib {
                    both += 1;
                }
            }
        }
        let count = (a.width.min(b.width) as f64) * (height as f64);
        let mae = error / (count * 3.0).max(1.0);
        let only_ours = (ink_a.saturating_sub(both)) as f64 * 100.0 / count.max(1.0);
        let only_theirs = (ink_b.saturating_sub(both)) as f64 * 100.0 / count.max(1.0);
        println!(
            "{page}\t{mae:.2}\t{only_ours:.2}\t{only_theirs:.2}\t{}x{}",
            a.width.min(b.width),
            height
        );
        scores.push((*page, mae, only_ours, only_theirs));
    }

    scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    println!("\nworst pages by mean absolute error:");
    for (page, mae, only_ours, only_theirs) in scores.iter().take(10) {
        println!(
            "  page {page}: mae {mae:.2}, ink only ours {only_ours:.2}%, only theirs {only_theirs:.2}%"
        );
    }
    Ok(())
}
