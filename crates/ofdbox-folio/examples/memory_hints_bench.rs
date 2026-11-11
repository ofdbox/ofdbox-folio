//! Compares `MemoryHints` strategies while rendering many PDF pages.
//!
//! ```text
//! $env:OFDBOX_PDF_BACKEND = "hayro"
//! $env:OFDBOX_MEMORY_HINTS = "performance" # or "memoryusage"
//! cargo run -p ofdbox-folio --features "pdf,hayro-syntax,gpu27" \
//!     --example memory_hints_bench -- input.pdf 200
//! ```
//!
//! The process renders the pages, prints its PID, then waits so an external
//! profiler can sample private bytes and GPU memory counters.

use std::env;
use std::time::Duration;

use ofdbox_folio::render::{MemoryHints, WgpuBackend, WgpuContext, WgpuContextOptions, WgpuTarget};
use ofdbox_folio::{Document, OpenOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let input = args.next().ok_or("missing input document path")?;
    let pages = args
        .next()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(200);

    let memory_hints = match env::var("OFDBOX_MEMORY_HINTS")
        .unwrap_or_else(|_| "performance".to_owned())
        .to_ascii_lowercase()
        .as_str()
    {
        "memoryusage" | "memory-usage" => MemoryHints::MemoryUsage,
        _ => MemoryHints::Performance,
    };
    eprintln!("memory_hints={memory_hints:?}");

    let mut document = Document::open_path(&input, OpenOptions::default())?;
    let context = WgpuContext::new_blocking_with_options(WgpuContextOptions {
        memory_hints,
        ..Default::default()
    })?;
    let backend = WgpuBackend::new(context)?;

    let page_count = document.info().page_count.min(pages);
    for index in 0..page_count {
        let page = document.page(index)?;
        let target = WgpuTarget::from_size(backend.context(), page.display_size(), 96.0)?;
        backend.render_page(&page, &target)?;
        drop(target);
        if index % 20 == 0 {
            eprintln!("page {index}");
        }
    }

    eprintln!("pid={} rendered={page_count}", std::process::id());
    std::thread::sleep(Duration::from_secs(30));
    Ok(())
}
