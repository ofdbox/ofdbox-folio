//! Measures open and first-page costs of the hayro PDF source on a large document.
//!
//! cargo run -p ofdbox-folio-pdf --features hayro-syntax --example hayro_large_doc -- <file.pdf>
//!
//! The program pauses between phases so an external process monitor can sample
//! peak working set; it prints its own PID for that purpose.

#[cfg(feature = "hayro-syntax")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ofdbox_folio_ir::{DocumentSource, Element, Group};
    use ofdbox_folio_pdf::hayro::HayroPdfDocument;
    use std::time::{Duration, Instant};

    fn count(group: &Group, elements: &mut usize) {
        for element in &group.children {
            match element {
                Element::Group(child) => count(child, elements),
                _ => *elements += 1,
            }
        }
    }

    fn phase(label: &str) {
        println!("phase: {label}");
        std::io::Write::flush(&mut std::io::stdout()).ok();
        std::thread::sleep(Duration::from_millis(1500));
    }

    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .expect("usage: hayro_large_doc <file.pdf> [--mmap]");
    let use_mmap = args.iter().any(|argument| argument == "--mmap");
    println!("pid: {}", std::process::id());
    let (mut document, open_ms) = if use_mmap {
        println!("mode: mmap");
        let start = Instant::now();
        let document = HayroPdfDocument::open_mmap(path)?;
        (document, start.elapsed().as_secs_f64() * 1000.0)
    } else {
        println!("mode: vec");
        let bytes = std::fs::read(path)?;
        println!("file_mb: {:.1}", bytes.len() as f64 / (1024.0 * 1024.0));
        phase("loaded-bytes");
        let start = Instant::now();
        let document = HayroPdfDocument::open_bytes(bytes)?;
        (document, start.elapsed().as_secs_f64() * 1000.0)
    };
    let page_count = document.info().page_count;
    println!("open_ms: {open_ms:.2}");
    println!("pages: {page_count}");
    phase("opened");

    for index in [0, page_count / 2, page_count - 1] {
        let start = Instant::now();
        let page = document.load_page(index)?;
        let build_ms = start.elapsed().as_secs_f64() * 1000.0;
        let mut elements = 0;
        count(&page.content.root, &mut elements);
        println!(
            "page {index}: build_ms={build_ms:.2} size={:.2}x{:.2}mm elements={elements} text_chars={}",
            page.content.size.width,
            page.content.size.height,
            page.text.plain_text().chars().count()
        );
        phase("page-loaded");
    }
    Ok(())
}

#[cfg(not(feature = "hayro-syntax"))]
fn main() {
    eprintln!("enable the hayro-syntax feature");
}
