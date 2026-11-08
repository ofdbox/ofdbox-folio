//! Loads one PDF page with the feature-gated hayro-syntax backend.
//!
//! cargo run -p ofdbox-folio-pdf --features hayro-syntax --example hayro_backend -- file.pdf 0

#[cfg(feature = "hayro-syntax")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ofdbox_folio_ir::{DocumentSource, Element, Group};

    fn count(group: &Group, elements: &mut usize, paths: &mut usize) {
        for element in &group.children {
            match element {
                Element::Group(child) => count(child, elements, paths),
                Element::Path(_) => {
                    *elements += 1;
                    *paths += 1;
                }
                _ => *elements += 1,
            }
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: hayro_backend <file.pdf> [page]");
    let index: usize = args
        .get(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let bytes = std::fs::read(path)?;
    let mut document = ofdbox_folio_pdf::hayro::HayroPdfDocument::open_bytes(bytes)?;
    let info = document.info().clone();
    let page = document.load_page(index)?;
    let mut elements = 0;
    let mut paths = 0;
    count(&page.content.root, &mut elements, &mut paths);
    println!(
        "{} pages; page {} size {:?}x{:?}; elements={elements} paths={paths} text={:?}",
        info.page_count,
        index,
        page.content.size.width,
        page.content.size.height,
        page.text.plain_text().chars().take(80).collect::<String>(),
    );
    Ok(())
}

#[cfg(not(feature = "hayro-syntax"))]
fn main() {
    eprintln!("enable the hayro-syntax feature");
}
