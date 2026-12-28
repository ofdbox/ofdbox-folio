//! End-to-end tests for the restricted LaTeX reader.

use ofdbox_folio_ir::{Block, Inline, MathRun, Paragraph, Table};
use ofdbox_folio_latex::{LatexOptions, read_latex};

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
    let png = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];
    let path = std::env::temp_dir().join(format!("ofdbox-folio-latex-{}.png", std::process::id()));
    std::fs::write(&path, png).expect("write image");
    let options = LatexOptions::default().with_base_dir(path.parent().unwrap());
    let source = r#"
\begin{document}
Before \includegraphics[width=4cm]{image.png} after.
\end{document}
"#
    .replace("image.png", path.file_name().unwrap().to_str().unwrap());
    let document = read_latex(&source, &options);
    let _ = std::fs::remove_file(&path);
    let paragraph = paragraphs(&document)
        .into_iter()
        .find(|paragraph| {
            paragraph
                .runs
                .iter()
                .any(|inline| matches!(inline, Inline::Image(_)))
        })
        .expect("image paragraph");
    let image = paragraph
        .runs
        .iter()
        .find_map(|inline| match inline {
            Inline::Image(image) => Some(image),
            _ => None,
        })
        .expect("inline image");
    let (width, height) = image.size.expect("image size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 20);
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
