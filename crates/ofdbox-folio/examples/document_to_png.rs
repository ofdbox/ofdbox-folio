//! Renders every page of a document to PNG, whatever its format.
//!
//! ```text
//! cargo run -p ofdbox-folio --example document_to_png -- input out/prefix [dpi]
//! ```
//!
//! Writes `prefix-001.png`, `prefix-002.png`, ... and prints one line per page.
//! OFD, PDF, DOCX and PPTX all go through the same reader, which is what makes a
//! side-by-side comparison with another renderer possible.

use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ofdbox_folio::ir::{FontError, FontProvider, FontRequest};
use ofdbox_folio::render::{CpuRenderer, RasterTarget, RenderOptions};
use ofdbox_folio::{Document, OpenOptions};

/// Picks a font by name from the system font directories.
type FontCache = Arc<Mutex<HashMap<PathBuf, Option<Arc<[u8]>>>>>;

struct SystemFonts {
    cache: FontCache,
}

impl SystemFonts {
    fn new() -> Self {
        Self {
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl FontProvider for SystemFonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        let Some(path) = select_font(request) else {
            return Ok(None);
        };
        if let Some(cached) = self.cache.lock().expect("font cache").get(&path) {
            return Ok(cached.clone());
        }
        let bytes = std::fs::read(&path).ok().map(Arc::<[u8]>::from);
        self.cache
            .lock()
            .expect("font cache")
            .insert(path, bytes.clone());
        Ok(bytes)
    }
}

fn font_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(windows) {
        roots.push(PathBuf::from("C:/Windows/Fonts"));
    }
    roots.extend([
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
        PathBuf::from("/System/Library/Fonts"),
        PathBuf::from("/Library/Fonts"),
    ]);
    roots
}

fn select_font(request: &FontRequest<'_>) -> Option<PathBuf> {
    let name = format!(
        "{} {}",
        request.font_name.unwrap_or_default(),
        request.family_name.unwrap_or_default()
    )
    .to_ascii_lowercase();
    let mut candidates: Vec<&str> = Vec::new();
    if name.contains("宋") || name.contains("song") || name.contains("simsun") {
        candidates.extend(["simsun.ttc", "simsun.ttf"]);
    } else if name.contains("黑") || name.contains("hei") {
        candidates.extend(["simhei.ttf", "msyh.ttc"]);
    } else if name.contains("楷") || name.contains("kai") {
        candidates.extend(["simkai.ttf", "simsun.ttc"]);
    } else if name.contains("雅黑") || name.contains("yahei") {
        candidates.extend(["msyh.ttc", "msyh.ttf"]);
    } else if name.contains("wingdings 2") {
        candidates.extend(["WINGDNG2.TTF", "WINGDNG2.ttf"]);
    } else if name.contains("wingdings 3") {
        candidates.extend(["WINGDNG3.TTF", "WINGDNG3.ttf"]);
    } else if name.contains("wingdings") {
        candidates.extend(["wingding.ttf", "WINGDING.TTF"]);
    } else if name.contains("webdings") {
        candidates.extend(["Webdings.ttf", "webdings.ttf"]);
    } else if name.contains("symbol") {
        candidates.extend(["symbol.ttf", "SYMBOL.TTF"]);
    } else if name.contains("times") {
        candidates.extend(["times.ttf", "timesbd.ttf"]);
    } else if name.contains("tahoma") {
        candidates.extend(["tahoma.ttf", "tahomabd.ttf"]);
    } else if name.contains("courier") || name.contains("cour") {
        candidates.extend(["cour.ttf", "consola.ttf"]);
    } else if name.contains("arial") {
        candidates.extend(["arial.ttf", "arialbd.ttf"]);
    } else if name.contains("calibri") {
        candidates.extend(["calibri.ttf", "calibrib.ttf"]);
    }
    if request.fixed_width {
        candidates.extend(["consola.ttf", "cour.ttf"]);
    }
    candidates.extend([
        "HarmonyOS_Sans_SC_Regular.ttf",
        "NotoSansCJK-Regular.ttc",
        "NotoSansSC-Regular.otf",
        "arial.ttf",
        "msyh.ttc",
        "times.ttf",
        "simsun.ttc",
    ]);
    for root in font_roots() {
        for candidate in &candidates {
            let path = root.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("ttf") || extension.eq_ignore_ascii_case("ttc")
                }) {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let input = args.next().ok_or("missing input path")?;
    let prefix = args.next().ok_or("missing output prefix")?;
    let dpi = args
        .next()
        .map(|value| value.parse::<f64>())
        .transpose()?
        .unwrap_or(96.0);

    let mut document = Document::open_path(
        &input,
        OpenOptions {
            font_provider: Some(Box::new(SystemFonts::new())),
            ..OpenOptions::default()
        },
    )?;
    let mut renderer = CpuRenderer::new(RenderOptions::default());
    let pages = document.page_count();
    // `DOCUMENT_TO_PNG_BISECT=<page>` renders each element of that page on its
    // own and prints the centre pixel, so the element that paints the wrong
    // thing can be found by elimination.
    if let Ok(page_number) = env::var("DOCUMENT_TO_PNG_BISECT") {
        let index = page_number.parse::<usize>()?.saturating_sub(1);
        let page = document.page(index)?;
        let size = page.content.size;
        for (position, element) in page.content.root.children.iter().enumerate() {
            let mut scene = page.content.clone();
            scene.root.children = vec![element.clone()];
            let mut target = RasterTarget::from_size(size, dpi)?;
            renderer.render_scene(&scene, &mut target)?;
            let width = target.width() as usize;
            let x = width / 2;
            let y = target.height() as usize * 55 / 100;
            let pixel = &target.data()[(y * width + x) * 4..(y * width + x) * 4 + 4];
            println!("element {position}: centre pixel {pixel:?}");
        }
        return Ok(());
    }
    for index in 0..pages {
        let page = document.page(index)?;
        if env::var("DOCUMENT_TO_PNG_DEBUG").is_ok() {
            use ofdbox_folio::ir::Element;
            eprintln!("page {}: {} elements", index + 1, page.content.root.children.len());
            for element in &page.content.root.children {
                match element {
                    Element::Image(image) => eprintln!(
                        "  image at ({:.2},{:.2}) scale ({:.3},{:.3}) rect {:.2}x{:.2} {}x{} enc={}",
                        image.transform.e,
                        image.transform.f,
                        image.transform.a,
                        image.transform.d,
                        image.rect.width,
                        image.rect.height,
                        image.image.pixel_width,
                        image.image.pixel_height,
                        image.image.encoded.len()
                    ),
                    Element::Path(path) => eprintln!("  path fill={}", path.fill.is_some()),
                    Element::Text(_) => eprintln!("  text"),
                    Element::Group(group) => {
                        eprintln!("  group children={}", group.children.len())
                    }
                    _ => eprintln!("  other"),
                }
            }
        }
        let size = page.display_size();
        let mut target = RasterTarget::from_size(size, dpi)?;
        renderer.render_page(&page, &mut target)?;
        for diagnostic in renderer.take_report().diagnostics {
            eprintln!("page {} render: {:?}: {}", index + 1, diagnostic.code, diagnostic.message);
        }
        let path = format!("{prefix}-{:03}.png", index + 1);
        let file = File::create(&path)?;
        let mut encoder = png::Encoder::new(
            BufWriter::new(file),
            u32::from(target.width()),
            u32::from(target.height()),
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(target.data())?;
        println!(
            "{index}\t{path}\t{}x{}",
            target.width(),
            target.height()
        );
    }
    println!("pages={pages}");
    Ok(())
}
