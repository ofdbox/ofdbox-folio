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

fn count_images(element: &Element) -> usize {
    match element {
        Element::Image(_) => 1,
        Element::Group(group) => group.children.iter().map(count_images).sum(),
        Element::Annotation(annotation) => {
            count_images(&Element::Group(annotation.appearance.clone()))
        }
        Element::OptionalContent(optional) => optional.children.iter().map(count_images).sum(),
        _ => 0,
    }
}

fn image_positions(element: &Element, positions: &mut Vec<(f64, f64)>) {
    match element {
        Element::Image(image) => positions.push((image.transform.e, image.transform.f)),
        Element::Group(group) => {
            for child in &group.children {
                image_positions(child, positions);
            }
        }
        Element::Annotation(annotation) => {
            image_positions(&Element::Group(annotation.appearance.clone()), positions);
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                image_positions(child, positions);
            }
        }
        _ => {}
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

#[test]
fn subfigures_are_laid_out_side_by_side() {
    let directory = std::env::temp_dir().join(format!(
        "ofdbox-folio-latex-subfigures-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("create directory");
    let image = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    std::fs::write(directory.join("image.png"), image).expect("write image");
    let path = directory.join("paper.tex");
    std::fs::write(
        &path,
        r#"\documentclass{article}
\begin{document}
\begin{figure}[h]
\begin{subfigure}{0.45\textwidth}
\includegraphics[width=\textwidth]{image.png}
\caption{Left}
\end{subfigure}
\begin{subfigure}{0.45\textwidth}
\includegraphics[width=\textwidth]{image.png}
\caption{Right}
\end{subfigure}
\caption{Both}
\end{figure}
\end{document}"#,
    )
    .expect("write tex");
    let mut document = Document::open_path(&path, OpenOptions::default()).expect("open tex");
    let fixed = document.load_fixed_document().expect("load fixed");
    let mut positions = Vec::new();
    for page in &fixed.pages {
        for child in &page.content.root.children {
            image_positions(child, &mut positions);
        }
    }
    assert_eq!(
        positions.len(),
        2,
        "both subfigure images should be present"
    );
    assert!(
        (positions[0].1 - positions[1].1).abs() < 0.2,
        "subfigure images should share a top edge: {positions:?}"
    );
    assert!(
        (positions[1].0 - positions[0].0).abs() > 10.0,
        "subfigure images should be side by side: {positions:?}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn open_path_resolves_relative_images() {
    let directory =
        std::env::temp_dir().join(format!("ofdbox-folio-latex-images-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("create directory");
    let image = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    std::fs::write(directory.join("image.png"), image).expect("write image");
    let path = directory.join("paper.tex");
    std::fs::write(
        &path,
        r#"\documentclass{article}
\begin{document}
\includegraphics[width=4cm]{image.png}
\end{document}"#,
    )
    .expect("write tex");
    let mut document = Document::open_path(&path, OpenOptions::default()).expect("open tex path");
    let fixed = document.load_fixed_document().expect("load fixed");
    let images: usize = fixed
        .pages
        .iter()
        .flat_map(|page| page.content.root.children.iter())
        .map(count_images)
        .sum();
    assert!(
        images > 0,
        "relative image should resolve from the .tex directory"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
