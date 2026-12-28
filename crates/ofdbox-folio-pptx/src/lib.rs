//! PPTX (PresentationML) adaptation layer for OFDBox Folio.
//!
//! Reads a `.pptx` package into [`ofdbox_folio_ir::ComposedDocument`]: one
//! composed page per slide, sized in millimetres, ready for
//! `ofdbox_folio_layout::layout_composed`. It also writes [`ofdbox_folio_ir::FixedDocument`]
//! pages as a PPTX package with [`write_fixed`], mapping paths to DrawingML custom
//! geometry, text to text boxes and images to embedded media.
//!
//! This slice reads the package, the presentation part (slide size and order),
//! the theme (colour scheme, font scheme and the master's colour map), the slide
//! master and its layouts (including placeholder placement and text styles) and
//! the slide shape tree: autoshapes and connectors with their placement,
//! rotation, flips, groups, solid, gradient and pattern fills, strokes, pictures and text
//! bodies with their paragraphs, runs and bullets.
//!
//! A slide shape that declares no placement of its own inherits it from the
//! layout, which inherits from the master; text properties fall back to the
//! master's `p:txStyles`. Layout and master placeholder prompt text is never
//! drawn. Preset geometries are evaluated from their hand-written outlines or
//! the ECMA-376 DrawingML definition data, custom geometry is evaluated from its
//! guide formulas, and only names missing from both sources fall back to their
//! box. Tables (including PowerPoint's built-in
//! `Medium Style 2 - Accent 1` style), charts (column/bar, line, scatter, bubble,
//! radar, area, stock, surface and pie, with date axes and manual layouts),
//! SmartArt stored drawings, OLE preview pictures and WMF/EMF pictures with
//! native EMF+ playback are read; the remaining approximations are recorded as
//! diagnostics.
//!
//! # Units
//!
//! PresentationML stores every length in EMU (1 in = 914400, 1 mm = 36000). The
//! adapter converts to millimetres on the way into the IR, so no format unit ever
//! reaches the model. Text sizes are hundredths of a point and convert to twips.

mod chart;
mod package;
mod pattern;
mod presentation;
mod preset;
mod preset_geometry;
mod shape;
mod slide;
mod table;
mod template;
mod text;
mod theme;
mod writer;
mod xml;

use std::path::Path;

use ofdbox_folio_ir::ComposedDocument;

pub use presentation::{emu_to_mm, mm_to_emu};
pub use writer::{
    PptxUnsupportedGroupPolicy, PptxWriteOptions, write_fixed, write_fixed_path,
    write_fixed_with_report,
};

/// PPTX read options.
#[derive(Clone, Debug)]
pub struct PptxReadOptions {
    /// Byte limit for a single decompressed package part.
    pub max_part_bytes: usize,
    /// Maximum number of slides.
    pub max_slides: usize,
}

impl Default for PptxReadOptions {
    fn default() -> Self {
        Self {
            max_part_bytes: 64 * 1024 * 1024,
            max_slides: 100_000,
        }
    }
}

/// PPTX read error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PptxError {
    /// The ZIP container is unreadable.
    #[error("invalid PPTX package: {0}")]
    Package(String),
    /// A required part is missing or the structure does not match PresentationML.
    #[error("invalid PPTX structure: {0}")]
    Structure(String),
    /// A resource limit was exceeded.
    #[error("PPTX limit exceeded: {0}")]
    Limit(String),
    /// XML syntax error.
    #[error("PPTX XML parse failed: {0}")]
    Xml(String),
    /// File I/O failed.
    #[error("PPTX I/O failed: {0}")]
    Io(String),
    /// Image encoding or rasterization failed.
    #[error("PPTX image failed: {0}")]
    Image(String),
}

/// Whether the bytes look like a PPTX (a ZIP containing `ppt/presentation.xml`).
pub fn probe(bytes: &[u8]) -> bool {
    let Ok(archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return false;
    };
    archive.index_for_name("ppt/presentation.xml").is_some()
}

/// Read a PPTX from memory into Composed IR.
pub fn read(bytes: &[u8], options: &PptxReadOptions) -> Result<ComposedDocument, PptxError> {
    presentation::read(bytes, options)
}

/// Read a PPTX from a file into Composed IR.
pub fn read_path(
    path: impl AsRef<Path>,
    options: &PptxReadOptions,
) -> Result<ComposedDocument, PptxError> {
    let bytes = std::fs::read(path.as_ref()).map_err(|error| PptxError::Io(error.to_string()))?;
    read(&bytes, options)
}
