//! Opens a PDF through the facade and reports eager page metadata.
//!
//! Set OFDBOX_PDF_BACKEND=hayro to use the hayro source and the local-file
//! mmap path.
//!
//! cargo run -p ofdbox-folio --features hayro-syntax --example hayro_path -- <file.pdf>

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .expect("usage: hayro_path <file.pdf>");
    let start = std::time::Instant::now();
    let document = ofdbox_folio::Document::open_path(path, ofdbox_folio::OpenOptions::default())?;
    let open_ms = start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "format={:?} pages={} open_ms={open_ms:.2}",
        document.info().format,
        document.info().page_count
    );
    if std::env::args().any(|argument| argument == "--hold") {
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    Ok(())
}
