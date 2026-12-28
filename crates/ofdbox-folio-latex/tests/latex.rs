//! End-to-end tests for the restricted LaTeX reader.

use ofdbox_folio_ir::{Align, Block, Inline, MathRun, Paragraph, Table, Twips};
use ofdbox_folio_latex::{LatexOptions, read_latex};

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn image_test_dir(name: &str) -> std::path::PathBuf {
    let directory =
        std::env::temp_dir().join(format!("ofdbox-folio-latex-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("create image test directory");
    directory
}

fn text(paragraph: &Paragraph) -> String {
    let mut text = String::new();
    for inline in &paragraph.runs {
        match inline {
            Inline::Text(run) => text.push_str(&run.text),
            Inline::Math(math) => {
                if math.display {
                    text.push_str(&format!("$${}$$", math.source));
                } else {
                    text.push_str(&format!("${}$", math.source));
                }
            }
            Inline::Link(link) => {
                for inner in &link.runs {
                    if let Inline::Text(run) = inner {
                        text.push_str(&run.text);
                    }
                }
            }
            Inline::Note(note) => text.push_str(&format!("[{}]", note.id)),
            _ => {}
        }
    }
    text
}

fn paragraphs(document: &ofdbox_folio_ir::FlowDocument) -> Vec<&Paragraph> {
    document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .collect()
}

fn tables(document: &ofdbox_folio_ir::FlowDocument) -> Vec<&Table> {
    document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .filter_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .collect()
}

fn first_image_size(document: &ofdbox_folio_ir::FlowDocument) -> Option<(Twips, Twips)> {
    for block in document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
    {
        match block {
            Block::Image(image) => return image.size,
            Block::Paragraph(paragraph) => {
                if let Some(Inline::Image(image)) = paragraph
                    .runs
                    .iter()
                    .find(|inline| matches!(inline, Inline::Image(_)))
                {
                    return image.size;
                }
            }
            _ => {}
        }
    }
    None
}

#[test]
fn reads_title_sections_math_lists_footnotes_and_tabular() {
    let source = r#"
\documentclass{article}
\title{A \textbf{Small} Test}
\author{Alice}
\date{2026}
\newcommand{\R}{\mathbb{R}}
\newcommand{\vect}[1]{\mathbf{#1}}
\begin{document}
\maketitle
\section{Intro}
Hello \textbf{world} and $x_i + \frac{1}{2}$.
\begin{itemize}
\item First item
\item Second item with \emph{emphasis}
\end{itemize}
\begin{equation}
\vect{x} + \R^n
\end{equation}
A footnote here\footnote{Note text} and a \href{https://example.com}{link}.
\begin{tabular}{lc}
\hline
A & B \\
C & D \\
\hline
\end{tabular}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert_eq!(document.metadata.title.as_deref(), Some("A Small Test"));
    let paragraphs = paragraphs(&document);
    let all_text = paragraphs
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("Hello world and $x_i + \\frac{1}{2}$."),
        "{all_text}"
    );
    assert!(all_text.contains("First item"), "{all_text}");
    assert!(all_text.contains("Second item with emphasis"), "{all_text}");
    assert!(
        all_text.contains("$\\mathbf{x} + \\mathbb{R}^n$"),
        "{all_text}"
    );
    assert!(all_text.contains("A footnote here[1]"), "{all_text}");
    assert!(all_text.contains("link"), "{all_text}");
    assert_eq!(document.notes.len(), 1);
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("math formula"))
    );
    let tables = tables(&document);
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].rows.len(), 2);
    assert_eq!(tables[0].columns.len(), 2);
}

#[test]
fn expands_simple_macros_with_arguments() {
    let source = r#"
\newcommand{\R}{\mathbb{R}}
\newcommand{\vect}[1]{\mathbf{#1}}
\newcommand{\pair}[2]{(#1, #2)}
\begin{document}
Math: $\vect{x} \in \R^n$ and $\pair{a}{b}$.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("$\\mathbf{x} \\in \\mathbb{R}^n$"),
        "{all_text}"
    );
    assert!(all_text.contains("$(a, b)$"), "{all_text}");
}

#[test]
fn expands_optional_default_macro_arguments() {
    let source = r#"
\newcommand{\greet}[2][World]{Hello #1 #2}
\begin{document}
\greet{Alice}. \greet[Bob]{Carol}.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Hello World Alice."), "{all_text}");
    assert!(all_text.contains("Hello Bob Carol."), "{all_text}");
}

#[test]
fn keeps_verbatim_text_and_strips_comments_outside_it() {
    let source = r#"
\newcommand{\foo}{BAR}
\begin{document}
Visible % this comment is removed
text.
\begin{verbatim}
raw \foo % not a comment
\end{verbatim}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(
        texts.iter().any(|text| text.contains("Visible text.")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "raw \\foo % not a comment"),
        "{texts:?}"
    );
}

#[test]
fn reports_unsupported_commands_and_environments() {
    let source = r#"
\begin{document}
Before \unknown{kept} after.
\begin{unknownenv}
Inside.
\end{unknownenv}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let messages = document
        .report
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("unsupported LaTeX command")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("unsupported LaTeX environment")),
        "{messages:?}"
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Before kept after."), "{all_text}");
    assert!(all_text.contains("Inside."), "{all_text}");
}

#[test]
fn reads_images_and_computes_width_from_pixel_ratio() {
    let directory = image_test_dir("width");
    std::fs::write(directory.join("image.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);
    let document = read_latex(
        r#"
\begin{document}
Before \includegraphics[width=4cm]{image.png} after.
\end{document}
"#,
        &options,
    );
    let _ = std::fs::remove_dir_all(&directory);
    let (width, height) = first_image_size(&document).expect("image size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 20);
}

#[test]
fn supports_relative_width_scale_and_aspect_options() {
    let directory = image_test_dir("options");
    std::fs::write(directory.join("image.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);

    let relative = read_latex(
        r#"\begin{document}\includegraphics[width=0.5\textwidth]{image.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&relative).expect("relative width");
    assert_eq!(width.0, 4513);
    assert_eq!(height.0, 2257);

    let scaled = read_latex(
        r#"\begin{document}\includegraphics[scale=2]{image.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&scaled).expect("scale");
    assert_eq!((width.0, height.0), (120, 60));

    let em_relative = read_latex(
        r#"\begin{document}\includegraphics[height=4em]{image.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&em_relative).expect("em height");
    assert_eq!((width.0, height.0), (1760, 880));

    let fitted = read_latex(
        r#"\begin{document}\includegraphics[width=8cm,height=8cm,keepaspectratio]{image.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&fitted).expect("keepaspectratio");
    assert_eq!(width.to_mm().round() as i64, 80);
    assert_eq!(height.to_mm().round() as i64, 40);

    let stretched = read_latex(
        r#"\begin{document}\includegraphics[width=8cm,height=8cm]{image.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&stretched).expect("stretch");
    assert_eq!(width.to_mm().round() as i64, 80);
    assert_eq!(height.to_mm().round() as i64, 80);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn resolves_graphicspath_and_missing_extensions() {
    let directory = image_test_dir("graphicspath");
    let assets = directory.join("assets");
    std::fs::create_dir_all(&assets).expect("assets directory");
    std::fs::write(assets.join("figure.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);
    let document = read_latex(
        r#"
\graphicspath{{assets/}}
\begin{document}
\includegraphics[width=4cm]{figure}
\end{document}
"#,
        &options,
    );
    let (width, height) = first_image_size(&document).expect("image size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 20);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn figures_center_images_and_number_captions() {
    let directory = image_test_dir("figure");
    std::fs::write(directory.join("figure.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);
    let document = read_latex(
        r#"
\begin{document}
\begin{figure}[htbp]
\centering
\includegraphics[width=4cm]{figure.png}
\caption{A caption}
\end{figure}
\begin{table}[h]
\caption{A table}
\begin{tabular}{lc}
A & B \\
\end{tabular}
\end{table}
\end{document}
"#,
        &options,
    );
    let blocks = &document.sections[0].blocks;
    let image = blocks
        .iter()
        .find_map(|block| match block {
            Block::Image(image) => Some(image),
            _ => None,
        })
        .expect("block image");
    assert_eq!(image.align, Align::Center);
    let all_text = blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(text(paragraph)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Figure 1: A caption"), "{all_text}");
    assert!(all_text.contains("Table 1: A table"), "{all_text}");
    assert!(!all_text.contains("htbp"), "{all_text}");
    assert!(!all_text.contains("[h]"), "{all_text}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn warns_for_unsupported_image_options_and_missing_images() {
    let directory = image_test_dir("diagnostics");
    std::fs::write(directory.join("image.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);
    let document = read_latex(
        r#"
\begin{document}
\includegraphics[width=4cm,angle=90]{image.png}
\includegraphics{missing-image}
\end{document}
"#,
        &options,
    );
    let messages = document
        .report
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("angle") && message.contains("not supported")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("image not found: missing-image")),
        "{messages:?}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn parses_display_math_environments_without_auto_numbering() {
    let source = r#"
\begin{document}
Text.
\begin{align}
a &= b \\
c &= d
\end{align}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let math = paragraphs(&document)
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .find_map(|inline| match inline {
            Inline::Math(math) => Some(math),
            _ => None,
        })
        .expect("display math");
    assert!(math.display);
    assert!(math.source.contains("a &= b"));
    assert!(math.source.contains("\\begin{align*}"));
    assert!(math.source.contains("\\end{align*}"));
}

#[test]
fn math_run_can_be_constructed_directly() {
    let math = MathRun::new("x^2", ofdbox_folio_ir::TextStyle::default());
    assert!(!math.display);
    assert!(math.display().display);
}
