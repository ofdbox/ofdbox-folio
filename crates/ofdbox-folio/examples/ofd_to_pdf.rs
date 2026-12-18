//! OFD → Fixed IR → PDF verification.
//!
//! ```text
//! cargo run -p ofdbox-folio --example ofd_to_pdf -- in.ofd out.pdf
//! ```

use std::env;
use std::error::Error;
use std::fs;

use ofdbox_folio::ir::{DocumentSource, FixedDocument};
use ofdbox_folio::ofd::{OfdDocument, OfdReadOptions};
use ofdbox_folio::pdf::{PdfOptions, write_fixed};
use ofdbox_folio::{Document, OpenOptions};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let input = args.next().ok_or("usage: ofd_to_pdf <in.ofd> <out.pdf>")?;
    let output = args.next().ok_or("missing output PDF path")?;

    let mut source = OfdDocument::open_path(&input, OfdReadOptions::default())?;
    let page_count = source.page_count();
    let info = source.info().clone();
    let mut fixed = FixedDocument {
        metadata: info.metadata,
        outline: info.outline,
        ..FixedDocument::default()
    };
    for index in 0..page_count {
        fixed.pages.push(source.load_page(index)?);
    }
    let bytes = write_fixed(&fixed, &PdfOptions::default())?;
    fs::write(&output, &bytes)?;

    let written = Document::open_bytes(bytes.clone(), OpenOptions::default())?;
    println!(
        "pages: {page_count} -> {}  bytes: {}  title: {:?}",
        written.info().page_count,
        bytes.len(),
        written.info().metadata.title
    );
    if written.info().page_count != page_count {
        return Err("PDF page count does not match the source OFD".into());
    }
    Ok(())
}
