//! Dump what the metafile reader makes of a file: run as
//! `cargo run --example dump -- path/to/picture.emf`.

use ofdbox_folio_ir::{ComposedItem, ResourceStore};

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: dump <metafile>");
        return;
    };
    let bytes = std::fs::read(&path).expect("read the metafile");
    let mut store = ResourceStore::default();
    match ofdbox_folio_metafile::read(&bytes, &mut |image| store.add_image(image)) {
        Ok(picture) => {
            println!(
                "{path}: {} x {} mm, {} items, {} skipped",
                picture.width,
                picture.height,
                picture.items.len(),
                picture.skipped
            );
            for item in &picture.items {
                match item {
                    ComposedItem::Shape(shape) => {
                        let text = shape
                            .text
                            .as_ref()
                            .map(|flow| {
                                flow.blocks
                                    .iter()
                                    .filter_map(|block| match block {
                                        ofdbox_folio_ir::Block::Paragraph(paragraph) => Some(
                                            paragraph
                                                .runs
                                                .iter()
                                                .filter_map(|run| match run {
                                                    ofdbox_folio_ir::Inline::Text(text) => {
                                                        Some(text.text.clone())
                                                    }
                                                    _ => None,
                                                })
                                                .collect::<String>(),
                                        ),
                                        _ => None,
                                    })
                                    .collect::<String>()
                            })
                            .unwrap_or_default();
                        println!(
                            "  shape {:?} fill={:?} stroke={:?} transform={:?} text={text:?}",
                            shape.geometry,
                            shape.fill.is_some(),
                            shape.stroke.is_some(),
                            shape.transform
                        );
                    }
                    ComposedItem::Image(image) => println!(
                        "  image rect={:?} transform={:?}",
                        image.rect, image.transform
                    ),
                    other => println!("  {other:?}"),
                }
            }
            println!("resources: {} images", store.images().count());
            println!(
                "diagnostics: emf+ fallback={} legacy records={} legacy kinds={:?} emf+ skipped={:?} glyph-index text={}",
                picture.diagnostics.emf_plus_fallback,
                picture.diagnostics.legacy_fallback_records,
                picture.diagnostics.legacy_fallback_kinds,
                picture.diagnostics.emf_plus_skipped_records,
                picture.diagnostics.glyph_index_text,
            );
        }
        Err(error) => println!("{path}: {error}"),
    }
}
