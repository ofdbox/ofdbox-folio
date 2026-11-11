//! Renders PDF pages with the CPU backend only (no wgpu) and keeps the process
//! alive for external memory sampling.
//!
//! ```text
//! $env:OFDBOX_PDF_BACKEND = "hayro"
//! cargo run -p ofdbox-folio --features "pdf,hayro-syntax,cpu" \
//!     --example cpu_page_bench -- input.pdf 200
//! ```

use std::env;
use std::time::Duration;

use ofdbox_folio::render::{CpuRenderer, RasterTarget, RenderOptions};
use ofdbox_folio::{Document, OpenOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let input = args.next().ok_or("missing input document path")?;
    let pages = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(200);

    let mut document = Document::open_path(&input, OpenOptions::default())?;
    let mut renderer = CpuRenderer::new(RenderOptions::default());
    let count = document.info().page_count.min(pages);
    for index in 0..count {
        let page = document.page(index)?;
        let mut target = RasterTarget::from_size(page.display_size(), 96.0)?;
        renderer.render_scene(&page.content, &mut target)?;
        if index % 20 == 0 {
            eprintln!("page {index}");
        }
    }
    eprintln!("pid={} rendered={count}", std::process::id());
    std::thread::sleep(Duration::from_secs(30));
    Ok(())
}
