//! Prints how long composing and typesetting a deck takes, page by page.
//!
//! ```text
//! cargo run -p ofdbox-folio --example pptx_profile -- input.pptx
//! ```
//!
//! Useful when a deck makes the reader or the typesetter run away: the last
//! line printed names the page that is slow.

use std::env;
use std::fs;
use std::time::Instant;

use ofdbox_folio::fonts::SystemFonts;
use ofdbox_folio::ir::FontProvider;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = env::args().nth(1).ok_or("missing input path")?;
    let bytes = fs::read(&input)?;
    let started = Instant::now();
    let composed = ofdbox_folio::pptx::read(&bytes, &ofdbox_folio::pptx::PptxReadOptions::default())?;
    eprintln!(
        "compose: {:?}, {} pages, {} diagnostics",
        started.elapsed(),
        composed.pages.len(),
        composed.report.diagnostics.len()
    );
    let mut fonts: Box<dyn FontProvider> = Box::new(SystemFonts::new());
    let debug = env::var("PPTX_PROFILE_DEBUG").is_ok();
    let only = env::var("PPTX_PROFILE_PAGE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    for (index, page) in composed.pages.iter().enumerate() {
        if debug {
            use ofdbox_folio::ir::ComposedItem;
            eprintln!("page {}: {} items", index + 1, page.items.len());
            for item in &page.items {
                match item {
                    ComposedItem::Shape(shape) => eprintln!(
                        "  shape extent={:?} fill={:?} stroke={:?} text={:?}",
                        shape.geometry.extent(),
                        shape.fill.is_some(),
                        shape.stroke.is_some(),
                        shape
                            .text
                            .as_ref()
                            .map(|text| (text.extent, text.autofit, text.blocks.len()))
                    ),
                    ComposedItem::Image(image) => {
                        eprintln!("  image rect={:?} alpha={}", image.rect, image.alpha)
                    }
                    ComposedItem::Flow(flow) => eprintln!(
                        "  flow extent={:?} autofit={:?} blocks={}",
                        flow.extent,
                        flow.autofit,
                        flow.blocks.len()
                    ),
                    ComposedItem::Table(table) => eprintln!(
                        "  table cols={} rows={}",
                        table.table.columns.len(),
                        table.table.rows.len()
                    ),
                    ComposedItem::Group(group) => {
                        eprintln!("  group children={} clip={}", group.children.len(), group.clip.is_some())
                    }
                    _ => eprintln!("  other"),
                }
            }
        }
        if only.is_some_and(|only| only != index + 1) {
            continue;
        }
        // `PPTX_PROFILE_ITEM` typesets the page's items one at a time, so the
        // item that runs away is the last one printed.
        if env::var("PPTX_PROFILE_ITEM").is_ok() {
            for (position, item) in page.items.iter().enumerate() {
                eprintln!("  item {position}: start");
                let mut single = composed.clone();
                single.pages = vec![ofdbox_folio::ir::ComposedPage {
                    items: vec![item.clone()],
                    ..page.clone()
                }];
                let started = Instant::now();
                match ofdbox_folio::layout::layout_composed(&single, fonts.as_mut()) {
                    Ok(fixed) => eprintln!(
                        "  item {position}: {:?}, {} elements",
                        started.elapsed(),
                        fixed.pages[0].content.root.children.len()
                    ),
                    Err(error) => eprintln!("  item {position}: error {error}"),
                }
            }
            continue;
        }
        let mut single = composed.clone();
        single.pages = vec![page.clone()];
        let started = Instant::now();
        match ofdbox_folio::layout::layout_composed(&single, fonts.as_mut()) {
            Ok(fixed) => eprintln!(
                "page {}: {:?}, {} elements, {} text items",
                index + 1,
                started.elapsed(),
                fixed.pages[0].content.root.children.len(),
                fixed.pages[0].text.items.len()
            ),
            Err(error) => eprintln!("page {}: error {error}", index + 1),
        }
    }
    Ok(())
}
