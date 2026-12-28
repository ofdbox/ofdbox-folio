//! LaTeX adapter integration through the facade reader.

#![cfg(all(feature = "latex", feature = "layout"))]

use std::sync::Arc;

use ofdbox_folio::ir::{Element, FontError, FontProvider, FontRequest, SourceFormat};
use ofdbox_folio::{Document, OpenOptions, ReaderOptions};

struct NoFonts;

impl FontProvider for NoFonts {
    fn load(&mut self, _request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        Ok(None)
    }
}

fn count_paths(element: &Element) -> usize {
    match element {
        Element::Path(_) => 1,
        Element::Group(group) => group.children.iter().map(count_paths).sum(),
        Element::OptionalContent(optional) => optional.children.iter().map(count_paths).sum(),
        _ => 0,
    }
}

fn source() -> Vec<u8> {
    r#"
\documentclass{article}
\title{Math Demo}
\newcommand{\R}{\mathbb{R}}
\begin{document}
\maketitle
\section{Formulas}
Inspect $\R^n$ and \textbf{bold}.
\begin{equation}
\frac{1}{2}
\end{equation}
\end{document}
"#
    .as_bytes()
    .to_vec()
}

#[test]
fn facade_reads_latex_and_keeps_math_as_paths() {
    let mut fonts = NoFonts;
    let mut document = Document::from_latex(
        &source(),
        &mut fonts,
        &ofdbox_folio::latex::LatexOptions::default(),
        ReaderOptions::default(),
    )
    .expect("from_latex");
    assert_eq!(document.format(), SourceFormat::Latex);
    assert!(document.page_count() > 0);
    let fixed = document.load_fixed_document().expect("load fixed");
    let paths: usize = fixed.pages[0]
        .content
        .root
        .children
        .iter()
        .map(count_paths)
        .sum();
    assert!(paths > 0, "formula output must reach the fixed page");
}

#[test]
fn open_bytes_accepts_the_latex_format_hint() {
    let options = OpenOptions {
        format: Some(SourceFormat::Latex),
        ..OpenOptions::default()
    };
    let document = Document::open_bytes(source(), options).expect("open LaTeX");
    assert_eq!(document.format(), SourceFormat::Latex);
    assert!(document.page_count() > 0);
}

#[test]
fn open_path_detects_tex_extension() {
    let path = std::env::temp_dir().join(format!(
        "ofdbox-folio-latex-open-{}.tex",
        std::process::id()
    ));
    std::fs::write(&path, source()).expect("write tex");
    let document = Document::open_path(&path, OpenOptions::default());
    let _ = std::fs::remove_file(&path);
    let document = document.expect("open tex path");
    assert_eq!(document.format(), SourceFormat::Latex);
    assert!(document.page_count() > 0);
}
