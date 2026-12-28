//! Deterministic mutation smoke tests for the document readers.
//!
//! These complement the format-specific parsers by feeding truncated, bit-flipped
//! and scrambled copies of real fixtures (and arbitrary bytes) through the
//! facade. They are not a replacement for coverage-guided fuzzing, but they run
//! on every CI invocation and catch parser panics or runaway page counts.

#![cfg(all(feature = "ofd", feature = "pdf"))]

use std::panic::AssertUnwindSafe;

use ofdbox_folio::ir::SourceFormat;
use ofdbox_folio::{Document, OpenOptions};

struct Fixture {
    name: &'static str,
    format: SourceFormat,
    bytes: &'static [u8],
}

fn fixtures() -> Vec<Fixture> {
    vec![
        Fixture {
            name: "annotation-actions.ofd",
            format: SourceFormat::Ofd,
            bytes: include_bytes!("../../ofdbox-folio-ofd/tests/fixtures/annotation-actions.ofd"),
        },
        Fixture {
            name: "signed.ofd",
            format: SourceFormat::Ofd,
            bytes: include_bytes!("../../ofdbox-folio-ofd/tests/fixtures/signed.ofd"),
        },
        Fixture {
            name: "hidden-ocg.pdf",
            format: SourceFormat::Pdf,
            bytes: include_bytes!("../../ofdbox-folio-pdf/tests/fixtures/hidden-ocg.pdf"),
        },
        Fixture {
            name: "soft-mask.pdf",
            format: SourceFormat::Pdf,
            bytes: include_bytes!("../../ofdbox-folio-pdf/tests/fixtures/soft-mask.pdf"),
        },
        Fixture {
            name: "encrypted_user.pdf",
            format: SourceFormat::Pdf,
            bytes: include_bytes!("../../ofdbox-folio-pdf/tests/fixtures/encrypted_user.pdf"),
        },
    ]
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

fn try_open(bytes: Vec<u8>, format: Option<SourceFormat>) {
    let options = OpenOptions {
        format,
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

#[test]
fn malformed_fixture_copies_do_not_panic() {
    for (fixture_index, fixture) in fixtures().into_iter().enumerate() {
        for iteration in 0..24_u64 {
            let mutated = mutate(
                fixture.bytes,
                0x9E37_79B9_7F4A_7C15 ^ ((fixture_index as u64) << 32) ^ iteration,
            );
            let format = fixture.format;
            let result = std::panic::catch_unwind(AssertUnwindSafe(move || {
                try_open(mutated, Some(format));
            }));
            if let Err(payload) = result {
                panic!(
                    "reader panicked for fixture {} iteration {iteration}: {}",
                    fixture.name,
                    panic_message(&payload)
                );
            }
        }
    }
}

#[test]
fn arbitrary_bytes_do_not_panic() {
    let formats = [None, Some(SourceFormat::Ofd), Some(SourceFormat::Pdf)];
    for format in formats {
        let mut state = 0xD1B5_4A32_D192_ED03_u64;
        for _ in 0..32 {
            let length = (next(&mut state) % 256) as usize;
            let mut bytes = Vec::with_capacity(length);
            for _ in 0..length {
                bytes.push(next(&mut state) as u8);
            }
            let result = std::panic::catch_unwind(AssertUnwindSafe(move || {
                try_open(bytes, format);
            }));
            if let Err(payload) = result {
                panic!(
                    "reader panicked for arbitrary {format:?} bytes: {}",
                    panic_message(&payload)
                );
            }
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
