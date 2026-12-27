//! The one-way typesetting engine of OFDBox Folio.
//!
//! It takes [`ofdbox_folio_ir::FlowDocument`] and a font provider as input and
//! outputs [`ofdbox_folio_ir::FixedDocument`]. Layout is the only path from Flow
//! to Fixed; no reverse conversion is provided, and no rendering or file IO is
//! performed.
//!
//! [`layout_composed`] is the second way into Fixed IR: it typesets a
//! [`ofdbox_folio_ir::ComposedDocument`], whose pages are already composed and
//! whose text regions still hold Flow IR blocks. It preserves the page count and
//! reuses the page engine for every text box.
//!
//! The engine covers paragraphs (indent, line spacing, alignment and
//! justification), inline/block/floating images, tables, headers and footers,
//! footnotes and endnotes, automatic tables of contents, page breaks, page
//! number fields and heading outlines. The frozen rules live in
//! `crates/ofdbox-folio-layout/CONTRACT.md`.

mod composed;
mod engine;

pub use composed::{layout_composed, layout_composed_with};
pub use engine::{
    LAYOUT_VERSION, LayoutError, LayoutOptions, layout, layout_with, layout_with_page_callback,
};
