//! Compares the lopdf and hayro-syntax PDF backends on a directory of PDFs.
//!
//! cargo run -p ofdbox-folio-pdf --features hayro-syntax --example pdf_backend_compare -- <dir>

#[cfg(feature = "hayro-syntax")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ofdbox_folio_ir::{DocumentSource, Element, Group};
    use ofdbox_folio_pdf::hayro::HayroPdfDocument;
    use ofdbox_folio_pdf::{PdfDocument, PdfReadOptions};
    use std::path::Path;

    fn collect(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, files);
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            {
                files.push(path);
            }
        }
    }

    fn counts(group: &Group, elements: &mut usize, paths: &mut usize, images: &mut usize) {
        for element in &group.children {
            match element {
                Element::Group(child) => counts(child, elements, paths, images),
                Element::Path(_) => {
                    *elements += 1;
                    *paths += 1;
                }
                Element::Image(_) => {
                    *elements += 1;
                    *images += 1;
                }
                _ => *elements += 1,
            }
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let directory = args.get(1).expect("usage: pdf_backend_compare <dir>");
    let mut files = Vec::new();
    collect(Path::new(directory), &mut files);
    files.sort();
    println!(
        "file\tlopdf_pages\thayro_pages\tsame_text\tlopdf_chars\thayro_chars\tlopdf_elements\thayro_elements\tlopdf_paths\thayro_paths\tlopdf_images\thayro_images\terror"
    );
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut same_text = 0usize;
    let mut page_mismatch = 0usize;
    for path in files {
        let name = path.display().to_string();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed += 1;
                println!("{name}\tERR\tERR\tfalse\t0\t0\t0\t0\t0\t0\t0\t0\tread:{error}");
                continue;
            }
        };
        let lopdf = PdfDocument::open_bytes(bytes.clone(), PdfReadOptions::default());
        let hayro = HayroPdfDocument::open_bytes(bytes);
        match (lopdf, hayro) {
            (Ok(mut lopdf), Ok(mut hayro)) => {
                ok += 1;
                let lopdf_pages = lopdf.info().page_count;
                let hayro_pages = hayro.info().page_count;
                if lopdf_pages != hayro_pages {
                    page_mismatch += 1;
                }
                let (lopdf_chars, lopdf_elements, lopdf_paths, lopdf_images, lopdf_text) =
                    match lopdf.load_page(0) {
                        Ok(page) => {
                            let mut elements = 0;
                            let mut paths = 0;
                            let mut images = 0;
                            counts(&page.content.root, &mut elements, &mut paths, &mut images);
                            let text = page.text.plain_text();
                            (text.chars().count(), elements, paths, images, text)
                        }
                        Err(_) => (0, 0, 0, 0, String::new()),
                    };
                let (hayro_chars, hayro_elements, hayro_paths, hayro_images, text_equal) =
                    match hayro.load_page(0) {
                        Ok(page) => {
                            let mut elements = 0;
                            let mut paths = 0;
                            let mut images = 0;
                            counts(&page.content.root, &mut elements, &mut paths, &mut images);
                            let text = page.text.plain_text();
                            (
                                text.chars().count(),
                                elements,
                                paths,
                                images,
                                text == lopdf_text,
                            )
                        }
                        Err(_) => (0, 0, 0, 0, false),
                    };
                if text_equal {
                    same_text += 1;
                }
                println!(
                    "{name}\t{lopdf_pages}\t{hayro_pages}\t{text_equal}\t{lopdf_chars}\t{hayro_chars}\t{lopdf_elements}\t{hayro_elements}\t{lopdf_paths}\t{hayro_paths}\t{lopdf_images}\t{hayro_images}\t"
                );
            }
            (lopdf, hayro) => {
                failed += 1;
                let error = match (lopdf, hayro) {
                    (Err(error), _) => format!("lopdf:{error}"),
                    (_, Err(error)) => format!("hayro:{error}"),
                    _ => "unknown".to_owned(),
                };
                println!("{name}\tERR\tERR\tfalse\t0\t0\t0\t0\t0\t0\t0\t0\t{error}");
            }
        }
    }
    eprintln!(
        "summary: ok={ok} failed={failed} same_text={same_text} page_mismatch={page_mismatch}"
    );
    Ok(())
}

#[cfg(not(feature = "hayro-syntax"))]
fn main() {
    eprintln!("enable the hayro-syntax feature");
}
