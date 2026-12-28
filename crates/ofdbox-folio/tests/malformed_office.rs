//! Deterministic mutation smoke tests for the DOCX and PPTX readers.
//!
//! The packages are generated in memory so the test does not depend on a binary
//! fixture. Mutating them exercises ZIP, XML and archive error paths through the
//! facade without a parser panic.

#![cfg(all(feature = "docx", feature = "pptx"))]

use std::panic::AssertUnwindSafe;

use ofdbox_folio::ir::{
    Block, FixedDocument, FlowDocument, Group, Matrix, Metadata, Page, PageInfo, Paragraph, Rect,
    Scene, Size, SourceFormat, TextStyle,
};
use ofdbox_folio::{Document, OpenOptions};

fn docx_bytes() -> Vec<u8> {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Paragraph(Paragraph::plain(
        "Mutation smoke",
        TextStyle::default(),
    )));
    ofdbox_folio::docx::write_flow(&flow, &ofdbox_folio::docx::DocxWriteOptions::default())
        .expect("write DOCX")
}

fn pptx_bytes() -> Vec<u8> {
    let size = Size::new(100.0, 60.0);
    let mut document = FixedDocument::default();
    document.pages.push(Page::new(
        PageInfo {
            media_box: Rect::new(0.0, 0.0, size.width, size.height),
            crop_box: Rect::new(0.0, 0.0, size.width, size.height),
            ..PageInfo::default()
        },
        Scene {
            size,
            root: Group::new(Matrix::IDENTITY),
            ..Scene::default()
        },
    ));
    ofdbox_folio::pptx::write_fixed(&document, &ofdbox_folio::pptx::PptxWriteOptions::default())
        .expect("write PPTX")
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn mutate(base: &[u8], seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = base.to_vec();
    if bytes.is_empty() {
        return bytes;
    }
    match next(&mut state) % 5 {
        0 => {
            let length = (next(&mut state) as usize) % bytes.len();
            bytes.truncate(length);
        }
        1 => {
            let index = (next(&mut state) as usize) % bytes.len();
            let bit = 1_u8 << ((next(&mut state) % 8) as u8);
            bytes[index] ^= bit;
        }
        2 => {
            let start = (next(&mut state) as usize) % bytes.len();
            let count = (1 + (next(&mut state) as usize % 16)).min(bytes.len() - start);
            bytes[start..start + count].fill(0);
        }
        3 => {
            let start = (next(&mut state) as usize) % bytes.len();
            let count = (1 + (next(&mut state) as usize % 16)).min(bytes.len() - start);
            bytes[start..start + count].fill(0xFF);
        }
        _ => {
            let left = (next(&mut state) as usize) % bytes.len();
            let right = (next(&mut state) as usize) % bytes.len();
            bytes.swap(left, right);
        }
    }
    bytes
}

fn try_open(bytes: Vec<u8>, format: SourceFormat) {
    let options = OpenOptions {
        format: Some(format),
        ..OpenOptions::default()
    };
    if let Ok(mut document) = Document::open_bytes(bytes, options) {
        let pages = document.page_count().min(8);
        for page in 0..pages {
            let _ = document.page_or_placeholder(page);
        }
        if pages > 0 {
            let _ = document.page_text(0);
        }
    }
}

fn assert_no_panic(name: &str, iteration: u64, format: SourceFormat, bytes: Vec<u8>) {
    let result = std::panic::catch_unwind(AssertUnwindSafe(move || {
        try_open(bytes, format);
    }));
    if let Err(payload) = result {
        panic!(
            "reader panicked for {name} mutation {iteration}: {}",
            panic_message(&payload)
        );
    }
}

#[test]
fn malformed_docx_and_pptx_copies_do_not_panic() {
    for (name, format, base) in [
        ("generated.docx", SourceFormat::Docx, docx_bytes()),
        ("generated.pptx", SourceFormat::Pptx, pptx_bytes()),
    ] {
        for iteration in 0..20_u64 {
            let mutated = mutate(&base, 0xA076_1D64_78BD_642F ^ iteration);
            assert_no_panic(name, iteration, format, mutated);
        }
    }
}

#[test]
fn arbitrary_office_bytes_do_not_panic() {
    let mut state = 0xE703_7ED1_A0B4_28DB_u64;
    for format in [SourceFormat::Docx, SourceFormat::Pptx] {
        for iteration in 0..16_u64 {
            let length = (next(&mut state) % 256) as usize;
            let mut bytes = Vec::with_capacity(length);
            for _ in 0..length {
                bytes.push(next(&mut state) as u8);
            }
            assert_no_panic("arbitrary", iteration, format, bytes);
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}
