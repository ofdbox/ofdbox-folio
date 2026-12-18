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

/// Print the fixed page's elements: images with the transform that places them,
/// and groups one level deeper.
fn walk_elements(prefix: &str, elements: &[ofdbox_folio::ir::Element], depth: usize) {
    use ofdbox_folio::ir::Element;
    if depth > 8 {
        return;
    }
    for element in elements {
        match element {
            Element::Image(image) => eprintln!(
                "{prefix}image at ({:.2},{:.2}) scale ({:.3},{:.3}) rect {:.2}x{:.2} alpha {:.2} {}x{}",
                image.transform.e,
                image.transform.f,
                image.transform.a,
                image.transform.d,
                image.rect.width,
                image.rect.height,
                image.alpha,
                image.image.pixel_width,
                image.image.pixel_height
            ),
            Element::Group(group) => {
                eprintln!("{prefix}group");
                walk_elements(&format!("{prefix}  "), &group.children, depth + 1);
            }
            Element::Path(_) => eprintln!("{prefix}path"),
            Element::Text(_) => eprintln!("{prefix}text"),
            _ => eprintln!("{prefix}other"),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = env::args().nth(1).ok_or("missing input path")?;
    let bytes = fs::read(&input)?;
    let started = Instant::now();
    let composed =
        ofdbox_folio::pptx::read(&bytes, &ofdbox_folio::pptx::PptxReadOptions::default())?;
    eprintln!(
        "compose: {:?}, {} pages, {} diagnostics",
        started.elapsed(),
        composed.pages.len(),
        composed.report.diagnostics.len()
    );
    // `PPTX_PROFILE_DIAGNOSTICS` prints what the reader reported, grouped by
    // message, and skips typesetting: the quickest way to see where a folder of
    // decks still loses content.
    if env::var("PPTX_PROFILE_DIAGNOSTICS").is_ok() {
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for diagnostic in &composed.report.diagnostics {
            *counts.entry(diagnostic.message.as_str()).or_default() += 1;
        }
        for (message, count) in counts {
            println!("{count}\t{message}");
        }
        return Ok(());
    }
    let mut fonts: Box<dyn FontProvider> = Box::new(SystemFonts::new());
    let debug = env::var("PPTX_PROFILE_DEBUG").is_ok();
    let only = env::var("PPTX_PROFILE_PAGE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    for (index, page) in composed.pages.iter().enumerate() {
        if debug {
            use ofdbox_folio::ir::ComposedItem;
            eprintln!("page {}: {} items", index + 1, page.items.len());
            eprintln!("  background: {:?}", page.background);
            for item in &page.items {
                match item {
                    ComposedItem::Shape(shape) => eprintln!(
                        "  shape at ({:.2},{:.2}) extent={:?} fill={} stroke={} text={:?}",
                        shape.transform.e,
                        shape.transform.f,
                        shape.geometry.extent(),
                        shape.fill.is_some(),
                        shape.stroke.is_some(),
                        shape.text.as_ref().map(|text| (
                            text.extent,
                            text.autofit,
                            text.blocks.len()
                        ))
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
                        eprintln!(
                            "  group children={} clip={}",
                            group.children.len(),
                            group.clip.is_some()
                        )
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
            Ok(fixed) => {
                eprintln!(
                    "page {}: {:?}, {} elements, {} text items",
                    index + 1,
                    started.elapsed(),
                    fixed.pages[0].content.root.children.len(),
                    fixed.pages[0].text.items.len()
                );
                if debug {
                    for item in &fixed.pages[0].text.items {
                        eprintln!(
                            "  text at ({:.2},{:.2}) {:.2}x{:.2} size {:.2} '{}'",
                            item.bbox.x,
                            item.bbox.y,
                            item.bbox.width,
                            item.bbox.height,
                            item.font_size,
                            item.run.text.chars().take(28).collect::<String>()
                        );
                    }
                    walk_elements("  ", &fixed.pages[0].content.root.children, 0);
                }
            }
            Err(error) => eprintln!("page {}: error {error}", index + 1),
        }
    }
    Ok(())
}
