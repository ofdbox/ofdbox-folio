//! Unified facade error.

use ofdbox_folio_ir::{DocumentError, PageError};

/// Facade error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Document open or page read error.
    #[error(transparent)]
    Document(#[from] DocumentError),
    /// Page-level error.
    #[error(transparent)]
    Page(#[from] PageError),
    /// OFD adapter error.
    #[cfg(feature = "ofd")]
    #[error(transparent)]
    Ofd(#[from] ofdbox_folio_ofd::OfdError),
    /// PDF adapter error.
    #[cfg(feature = "pdf")]
    #[error(transparent)]
    Pdf(#[from] ofdbox_folio_pdf::PdfError),
    /// DOCX adapter error.
    #[cfg(feature = "docx")]
    #[error(transparent)]
    Docx(#[from] ofdbox_folio_docx::DocxError),
    /// PPTX adapter error.
    #[cfg(feature = "pptx")]
    #[error(transparent)]
    Pptx(#[from] ofdbox_folio_pptx::PptxError),
    /// Markdown adapter error.
    #[cfg(feature = "markdown")]
    #[error(transparent)]
    Markdown(#[from] ofdbox_folio_markdown::MarkdownError),
    /// LaTeX adapter error.
    #[cfg(feature = "latex")]
    #[error(transparent)]
    Latex(#[from] ofdbox_folio_latex::LatexError),
    /// Flow → Fixed layout error.
    #[cfg(feature = "layout")]
    #[error(transparent)]
    Layout(#[from] ofdbox_folio_layout::LayoutError),
    /// Render error.
    #[cfg(any(feature = "cpu", feature = "gpu"))]
    #[error(transparent)]
    Render(#[from] ofdbox_folio_render::RenderError),
    /// Service-level failure, such as a render backend that cannot initialize.
    #[error("service error: {0}")]
    Service(String),
    /// A format that is not wired up yet.
    #[error("format not implemented yet: {0}")]
    UnsupportedFormat(String),
    /// I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
