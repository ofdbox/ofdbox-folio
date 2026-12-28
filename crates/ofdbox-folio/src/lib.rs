//! OFDBox Folio multi-format document engine facade.
//!
//! The facade unifies format probing, reader page caching, the creation API and
//! convenience conversions, and re-exports the internal crates. Concrete interfaces are
//! implemented step by step against the frozen public API contract.
//!
//! - [`ir`]: Flow IR, Fixed IR and reader contracts;
//! - [`Document`]: on-demand reader with a byte-budget cache;
//! - `PageLoader` (native `threaded` feature): optional background page loading;
//! - `layout`: one-way layout from Flow to Fixed;
//! - `render`: bitmap rendering of Fixed IR;
//! - `ofd` / `pdf` / `docx`: format adapters.

mod error;
#[cfg(all(not(target_arch = "wasm32"), feature = "threaded"))]
mod loader;
mod reader;

#[cfg(all(not(target_arch = "wasm32"), feature = "threaded"))]
pub use loader::{PageLoader, PageLoaderEvent, PageLoaderOptions};

#[cfg(all(feature = "threaded", target_arch = "wasm32"))]
compile_error!("the `threaded` feature is not available on wasm32");

/// Unified facade error.
pub use error::Error;
/// Common types for cross-page selection and search.
pub use ofdbox_folio_ir::{SearchHit, SearchQuery, Selection, TextPosition, TextRange};
/// Reader and cache types.
pub use reader::{
    CacheOptions, CacheStats, Document, OpenOptions, PageLoad, PageSelection, ParseStats,
    PdfBackend, PrefetchProgress, ReaderOptions, SearchProgress, parse_stats, reset_parse_stats,
    set_pdf_backend,
};

/// Flow IR, Fixed IR and reader contracts.
pub use ofdbox_folio_ir as ir;

/// Compile-time selectable page-snapshot service.
///
/// Native only: the service opens documents by path and produces page snapshots for the
/// render pipeline; wasm targets use `TileSource`/canvas2d presenters instead.
#[cfg(all(
    not(target_arch = "wasm32"),
    any(
        feature = "cpu",
        feature = "gpu27",
        feature = "gpu30",
        feature = "tiny-skia"
    )
))]
pub mod service;

/// System font resolution (family name → local font file), shared by the examples and the CLI.
pub mod fonts;

/// One-way layout from Flow IR to Fixed IR.
#[cfg(feature = "layout")]
pub use ofdbox_folio_layout as layout;

/// Bitmap rendering of Fixed IR.
#[cfg(any(
    feature = "cpu",
    feature = "gpu27",
    feature = "gpu30",
    feature = "tiny-skia"
))]
pub use ofdbox_folio_render as render;

/// Read/write adapter between OFD and Fixed IR.
#[cfg(feature = "ofd")]
pub use ofdbox_folio_ofd as ofd;

/// Read/write adapter between PDF and Fixed IR.
#[cfg(feature = "pdf")]
pub use ofdbox_folio_pdf as pdf;

/// Read/write adapter between DOCX and Flow IR.
#[cfg(feature = "docx")]
pub use ofdbox_folio_docx as docx;

/// Read/write adapter between PPTX and Fixed/Composed IR.
#[cfg(feature = "pptx")]
pub use ofdbox_folio_pptx as pptx;

/// Markdown to Flow IR adapter.
#[cfg(feature = "markdown")]
pub use ofdbox_folio_markdown as markdown;

/// LaTeX to Flow IR adapter.
#[cfg(feature = "latex")]
pub use ofdbox_folio_latex as latex;

/// RaTeX-backed math layout.
#[cfg(feature = "math")]
pub use ofdbox_folio_math as math;
