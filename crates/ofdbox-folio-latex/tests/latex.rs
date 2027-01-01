//! End-to-end tests for the restricted LaTeX reader.

use ofdbox_folio_ir::{
    Align, Block, ColumnWidth, DateTime, FieldKind, Inline, LineSpacing, Margins, MathRun,
    Paragraph, Rgba, Table, TableWidth, Twips, VMerge, VerticalAlign,
};
use ofdbox_folio_latex::{LatexOptions, read_latex, read_latex_path};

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

fn rgb(r: u8, g: u8, b: u8) -> Rgba {
    Rgba {
        r,
        g,
        b,
        a: 255,
        source: None,
    }
}

fn text_run<'a>(paragraph: &'a Paragraph, wanted: &str) -> &'a ofdbox_folio_ir::TextRun {
    paragraph
        .runs
        .iter()
        .find_map(|inline| match inline {
            Inline::Text(run) if run.text == wanted => Some(run),
            _ => None,
        })
        .unwrap_or_else(|| panic!("text run {wanted:?} not found"))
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

fn cell_paragraph(cell: &ofdbox_folio_ir::Cell) -> &Paragraph {
    cell.blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("cell paragraph")
}

fn area_cells(area: &ofdbox_folio_ir::HeaderFooter) -> &[ofdbox_folio_ir::Cell] {
    let Block::Table(table) = &area.blocks[0] else {
        panic!("header or footer table");
    };
    &table.rows[0].cells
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

fn link_colors(document: &ofdbox_folio_ir::FlowDocument) -> Vec<Rgba> {
    paragraphs(document)
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Link(link) => Some(link),
            _ => None,
        })
        .flat_map(|link| link.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Text(run) => Some(run.style.color.clone()),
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
        all_text.contains("\\mathbf{x} + \\mathbb{R}^n"),
        "{all_text}"
    );
    assert!(all_text.contains("\\tag{1}"), "{all_text}");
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
fn applies_hyperref_colors_and_pdf_metadata() {
    let document = read_latex(
        r#"\documentclass{article}
\definecolor{cvlinkcolor}{RGB}{6,125,233}
\hypersetup{colorlinks,linkcolor=cvlinkcolor,citecolor=cvlinkcolor,urlcolor=cvlinkcolor,pdfinfo={Title={Curriculum Vitae},Author={Lighton Phiri},Creator={Lighton Phiri},Subject={Curriculum Vitae},Keywords={Curriculum Vitae},CreationDate={D:20150513232724}}}
\begin{document}
\url{https://example.org/url} and \href{https://example.org/href}{href link}.
\end{document}"#,
        &LatexOptions::default(),
    );
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    assert_eq!(document.metadata.title.as_deref(), Some("Curriculum Vitae"));
    assert_eq!(document.metadata.author.as_deref(), Some("Lighton Phiri"));
    assert_eq!(
        document.metadata.subject.as_deref(),
        Some("Curriculum Vitae")
    );
    assert_eq!(document.metadata.creator.as_deref(), Some("Lighton Phiri"));
    assert_eq!(
        document.metadata.keywords,
        vec!["Curriculum Vitae".to_owned()]
    );
    assert_eq!(
        document.metadata.created,
        Some(DateTime {
            year: 2015,
            month: 5,
            day: 13,
            hour: 23,
            minute: 27,
            second: 24,
            utc_offset_minutes: 0,
        })
    );
    assert_eq!(
        link_colors(&document),
        vec![rgb(6, 125, 233), rgb(6, 125, 233)]
    );
}

#[test]
fn applies_hyperref_package_options_and_body_toggles() {
    let colored = read_latex(
        r#"\documentclass{article}
\usepackage[colorlinks,urlcolor=blue]{hyperref}
\begin{document}
\url{https://example.org}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(link_colors(&colored), vec![rgb(0, 0, 255)]);

    let default_color = read_latex(
        r#"\documentclass{article}
\usepackage[colorlinks]{hyperref}
\begin{document}
\url{https://example.org}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(link_colors(&default_color), vec![rgb(255, 0, 255)]);

    let direct_metadata = read_latex(
        r#"\documentclass{article}
\usepackage[colorlinks,urlcolor=blue,pdftitle={Direct Title},pdfauthor={Direct Author},pdfsubject={Direct Subject},pdfkeywords={one, two},pdfcreator={Direct Creator}]{hyperref}
\begin{document}
\url{https://example.org}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        direct_metadata.metadata.title.as_deref(),
        Some("Direct Title")
    );
    assert_eq!(
        direct_metadata.metadata.author.as_deref(),
        Some("Direct Author")
    );
    assert_eq!(
        direct_metadata.metadata.subject.as_deref(),
        Some("Direct Subject")
    );
    assert_eq!(
        direct_metadata.metadata.creator.as_deref(),
        Some("Direct Creator")
    );
    assert_eq!(
        direct_metadata.metadata.keywords,
        vec!["one".to_owned(), "two".to_owned()]
    );

    let hidden = read_latex(
        r#"\documentclass{article}
\usepackage[colorlinks,urlcolor=blue]{hyperref}
\begin{document}
\url{https://example.org/first}
\hypersetup{hidelinks}
\url{https://example.org/second}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert!(
        hidden.report.diagnostics.is_empty(),
        "{:?}",
        hidden.report.diagnostics
    );
    assert_eq!(link_colors(&hidden), vec![rgb(0, 0, 255), Rgba::BLACK]);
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

after blank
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
    assert!(texts.iter().any(|text| text == "after blank"), "{texts:?}");
    assert!(
        texts.iter().any(|text| text.is_empty()),
        "verbatim should preserve its blank line: {texts:?}"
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
fn consumes_line_break_optional_spacing() {
    let source = r#"
\begin{document}
First\\[3pt]
Second\\*[10pt]
Third\\
Fourth.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(all_text, "First\nSecond\nThird\nFourth.");
    assert!(!all_text.contains("3pt"), "{all_text:?}");
    assert!(!all_text.contains("10pt"), "{all_text:?}");
}

#[test]
fn parses_display_math_after_text_and_preserves_trailing_text() {
    let source = r#"
\begin{document}
Before \begin{eqnarray*}
a &=& \frac{1}{2} \\
b &=& c
\end{eqnarray*} after.

\begin{equation*}
x^2 + y^2
\end{equation*} tail.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("unsupported LaTeX command")),
        "{:?}",
        document.report.diagnostics
    );
    let paragraph_list = paragraphs(&document);
    let all_text = paragraph_list
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Before"), "{all_text:?}");
    assert!(all_text.contains("after."), "{all_text:?}");
    assert!(all_text.contains("tail."), "{all_text:?}");
    let math = paragraph_list
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Math(math) => Some(math),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(math.len(), 2);
    assert!(math.iter().all(|math| math.display));
    assert!(
        math[0].source.contains("\\begin{align*}"),
        "{:?}",
        math[0].source
    );
    assert!(math[1].source.contains("x^2 + y^2"), "{:?}", math[1].source);
}

#[test]
fn maps_common_latex_text_symbols() {
    let source = r#"
\begin{document}
\LaTeX{} and \TeX{} use \textbackslash, \ldots, \dots, \textbullet, \textasciitilde\ and \copyright{}.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(all_text, "LaTeX and TeX use \\, …, …, •, ~ and ©.");
}

#[test]
fn preserves_text_inside_common_inline_boxes() {
    let source = r#"
\begin{document}
\makebox[\textwidth-2\fboxsep][l]{made}
\framebox[4cm][r]{framed}
\raisebox{-0.2ex}[0pt][0pt]{raised}
\parbox[t][3cm][t]{0.5\linewidth}{parboxed}
\fbox{fboxed}
\colorbox[HTML]{CCFFFF}{colored}
\fcolorbox{red}{blue}{double framed}
\colorbox[HTML]{CCFFFF}{\makebox[\textwidth-2\fboxsep][l]{nested}}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        all_text.split_whitespace().collect::<Vec<_>>(),
        [
            "made", "framed", "raised", "parboxed", "fboxed", "colored", "double", "framed",
            "nested"
        ],
        "{all_text:?}"
    );
}

#[test]
fn composes_latex_accents_and_special_letters() {
    let source = r#"
\begin{document}
M\'{e}rida, Yucat\'{a}n, Acad\'{e}mico, Secci\'{o}n, Ra\'{u}l, Secretar\'{\i}a.
\"Uber, \~n, \^o, \c{c}, \v{s}, \u{a}, \H{o}, \r{a}, \k{e}, \.{z}.
\textbf{\'e} and \'{\textbf{e}}.
\i{} and \j{}; \o, \O, \aa, \AA, \ae, \AE, \oe, \OE, \ss, \l, \L.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    let normalized = all_text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        normalized,
        "Mérida, Yucatán, Académico, Sección, Raúl, Secretaría. Über, ñ, ô, ç, š, ă, ő, å, ę, ż. é and é. ı and ȷ; ø, Ø, å, Å, æ, Æ, œ, Œ, ß, ł, Ł."
    );
    let paragraph = paragraphs(&document)[0];
    let bold_accented = paragraph
        .runs
        .iter()
        .filter(|inline| matches!(inline, Inline::Text(run) if run.text == "é" && run.style.bold))
        .count();
    assert_eq!(bold_accented, 2);
}

#[test]
fn continues_brace_groups_across_comment_only_lines() {
    let source = r#"
\begin{document}
Before \textbf{one
% comment
two} after.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let paragraph_list = paragraphs(&document);
    assert_eq!(paragraph_list.len(), 1);
    let combined = text(paragraph_list[0]);
    assert!(!combined.contains('{'), "{combined:?}");
    assert!(!combined.contains('}'), "{combined:?}");
    assert!(combined.contains("Before one two after."), "{combined:?}");
}

#[test]
fn ignores_simple_command_assignments() {
    let source = r#"
\begin{document}
\StartingDayNumber=1
Visible.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("Visible."), "{all_text:?}");
    assert!(!all_text.contains("=1"), "{all_text:?}");
}

#[test]
fn unsupported_commands_do_not_consume_following_text() {
    let source = r#"
\begin{document}
A \unknown word.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let paragraph = paragraphs(&document)[0];
    assert_eq!(text(paragraph), "A word.");
    assert_eq!(paragraph.runs.len(), 1);
}

#[test]
fn renders_calendar_environment_as_seven_column_table() {
    let source = r#"
\documentclass[landscape,a4paper]{article}
\usepackage{calendar}
\begin{document}
\pagestyle{empty}
\noindent
\StartingDayNumber=2
\begin{center}
\textsc{\LARGE Week work}
\end{center}
\begin{calendar}{\hsize}
\day{}{\textbf{9am-5pm} \daysep Work at Max fiesta \\[3pt]}
\day{}{\textbf{7:00am-8:00} \daysep Athletics \\[3pt]
% commented event
\textbf{9am-11am} \daysep Class \\[3pt]}
\day{}{\textbf{7am-9am} \daysep English \\[3pt]}
\day{}{\textbf{9am-11am} \daysep Database \\[3pt]}
\day{}{\textbf{11:30am-13:30pm} \daysep Networks \\[3pt]}
\day{}{\textbf{13:00pm-17:00pm} \daysep Lab \\[3pt]}
\day{}{\textbf{16:00pm-18:00pm} \daysep Gym \\[3pt]}
\finishCalendar
\end{calendar}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );

    let table_list = tables(&document);
    let table = table_list.first().expect("calendar table");
    assert_eq!(table.columns.len(), 7);
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.header_rows, 1);
    assert!(table.borders.outer.is_some());
    assert!(table.borders.vertical.is_some());
    assert!(table.borders.horizontal.is_some());

    let header_names = table.rows[0]
        .cells
        .iter()
        .map(|cell| text(cell_paragraph(cell)).to_lowercase())
        .collect::<Vec<_>>();
    assert_eq!(
        header_names,
        [
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday"
        ]
    );

    assert_eq!(table.rows[1].cells.len(), 7);
    let first_cell = &table.rows[1].cells[0];
    assert_eq!(text(cell_paragraph(first_cell)), "1");
    let events = first_cell
        .blocks
        .iter()
        .skip(1)
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(text(paragraph)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(events.contains("9am-5pm"), "{events:?}");
    assert!(events.contains('—'), "{events:?}");
    assert!(!events.contains("[3pt]"), "{events:?}");
    assert!(!events.contains("daysep"), "{events:?}");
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
    let caption = blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) if text(paragraph) == "Figure 1: A caption" => {
                Some(paragraph)
            }
            _ => None,
        })
        .expect("figure caption");
    let caption_style = caption
        .runs
        .iter()
        .find_map(|inline| match inline {
            Inline::Text(run) => Some(&run.style),
            _ => None,
        })
        .expect("caption run");
    assert!(!caption_style.italic);
    assert_eq!(caption_style.size, Twips::from_pt(10.0));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn parses_subfigures_subcaptions_and_captionof() {
    let directory = image_test_dir("subfigure");
    std::fs::write(directory.join("figure.png"), TINY_PNG).expect("write image");
    let options = LatexOptions::default().with_base_dir(&directory);
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{figure*}[h]
\centering
\begin{subfigure}[b]{0.45\textwidth}
\includegraphics[width=\textwidth]{figure.png}
\caption{First sub}
\label{fig:first}
\end{subfigure}
\begin{subfigure}[b]{0.45\textwidth}
\includegraphics[width=\textwidth]{figure.png}
\subcaption{Second sub}
\end{subfigure}
\caption{Main caption}
\label{fig:main}
\end{figure*}
See \ref{fig:first} and \ref{fig:main}.

\begin{center}
\includegraphics[width=2cm]{figure.png}
\captionof{figure}{Standalone}
\label{fig:standalone}
\end{center}
\end{document}
"#,
        &options,
    );
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(
        texts.contains(&"Figure 1: Main caption".to_owned()),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.trim() == "See 1a and 1."),
        "{texts:?}"
    );
    assert!(
        texts.contains(&"Figure 2: Standalone".to_owned()),
        "{texts:?}"
    );
    let setup = document.sections[0].setup;
    let text_width = setup.width.0 - setup.margins.left.0 - setup.margins.right.0;
    let expected_width = Twips((text_width as f64 * 0.45).round() as i64);
    let row = document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .find_map(|block| match block {
            Block::Row(row) => Some(row),
            _ => None,
        })
        .expect("subfigure row");
    assert_eq!(row.cells.len(), 2);
    assert_eq!(row.alignment, Align::Center);
    for (cell, caption) in row.cells.iter().zip(["(a) First sub", "(b) Second sub"]) {
        assert_eq!(cell.width, expected_width);
        assert_eq!(cell.vertical_align, VerticalAlign::Bottom);
        let image = cell
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Image(image) => image.size,
                _ => None,
            })
            .expect("subfigure image");
        assert_eq!(image.0, expected_width);
        let caption_text = cell
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Paragraph(paragraph) => Some(text(paragraph)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(caption_text, caption);
    }
    let images = document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .filter_map(|block| match block {
            Block::Image(image) => image.size,
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].0, Twips::from_mm(20.0));
    let _ = std::fs::remove_dir_all(&directory);
}

#[cfg(feature = "image-options")]
fn write_large_png(path: &std::path::Path, width: u32, height: u32) {
    let file = std::fs::File::create(path).expect("create png");
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer
        .write_image_data(&vec![255_u8; (width * height * 4) as usize])
        .expect("png data");
}

#[cfg(feature = "image-options")]
#[test]
fn applies_image_angle_trim_and_viewport_options() {
    let directory = image_test_dir("transforms");
    std::fs::write(directory.join("tiny.png"), TINY_PNG).expect("write tiny image");
    write_large_png(&directory.join("large.png"), 100, 50);
    let options = LatexOptions::default().with_base_dir(&directory);

    let rotated = read_latex(
        r#"\begin{document}\includegraphics[width=4cm,angle=90]{large.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&rotated).expect("rotated size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 80);
    assert!(
        rotated
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("angle"))
    );

    let trimmed = read_latex(
        r#"\begin{document}\includegraphics[width=4cm,trim=1cm 0 0 0,clip]{large.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&trimmed).expect("trimmed size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 32);

    let viewport = read_latex(
        r#"\begin{document}\includegraphics[width=4cm,viewport=0 0 60 50]{large.png}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&viewport).expect("viewport size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 25);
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
\includegraphics[width=4cm,angle=45]{image.png}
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
            .any(|message| message.contains("angle") && message.contains("multiple of 90")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("image not found: missing-image")),
        "{messages:?}"
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("[image unavailable: missing-image]"),
        "{all_text}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[cfg(feature = "pdf-images")]
fn tiny_pdf() -> Vec<u8> {
    let content = "0 1 0 rg 10 10 30 30 re f\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 50] /Contents 4 0 R /Resources << >> >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[cfg(feature = "pdf-images")]
#[test]
fn renders_pdf_images_and_honors_page_option() {
    let directory = image_test_dir("pdf");
    std::fs::write(directory.join("image.pdf"), tiny_pdf()).expect("write pdf");
    let options = LatexOptions::default().with_base_dir(&directory);

    let document = read_latex(
        r#"\begin{document}\includegraphics[width=4cm,page=1]{image.pdf}\end{document}"#,
        &options,
    );
    let (width, height) = first_image_size(&document).expect("PDF image size");
    assert_eq!(width.to_mm().round() as i64, 40);
    assert_eq!(height.to_mm().round() as i64, 20);
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("PDF image"))
    );

    let missing_page = read_latex(
        r#"\begin{document}\includegraphics[page=2]{image.pdf}\end{document}"#,
        &options,
    );
    assert!(
        missing_page
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("PDF image"))
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn parses_table_alignment_rules_spans_and_multirow() {
    let source = r#"\documentclass{article}
\begin{document}
\begin{tabular}{@{}l r p{2.5cm}@{}}
\toprule
\multicolumn{2}{c}{Header} & Notes \\
\midrule
\multirow{2}{*}{A} & 1 & First \\
 & 2 & Second \\
\bottomrule
\end{tabular}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let table = tables(&document).into_iter().next().expect("table");
    assert_eq!(table.width, TableWidth::Auto);
    assert!(table.autofit);
    assert_eq!(table.columns.len(), 3);
    assert_eq!(
        table.columns[2].width,
        ColumnWidth::Twips(Twips::from_mm(25.0))
    );
    assert_eq!(table.header_rows, 1);
    assert_eq!(table.rows.len(), 3);
    assert!(table.rows[0].is_header);
    assert!(
        table.rows[0]
            .cells
            .iter()
            .all(|cell| cell.borders.top.is_some())
    );
    assert!(
        table.rows[1]
            .cells
            .iter()
            .all(|cell| cell.borders.top.is_some())
    );
    assert!(
        table.rows[2]
            .cells
            .iter()
            .all(|cell| cell.borders.bottom.is_some())
    );
    assert_eq!(table.rows[0].cells[0].span, 2);
    let header = table.rows[0].cells[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("header paragraph");
    assert_eq!(header.style.align, Align::Center);
    let right = table.rows[1].cells[1]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("right paragraph");
    assert_eq!(right.style.align, Align::Right);
    assert_eq!(table.rows[1].cells[0].v_merge, VMerge::Restart);
    assert_eq!(table.rows[1].cells[0].vertical_align, VerticalAlign::Center);
    assert_eq!(table.rows[2].cells[0].v_merge, VMerge::Continue);
    assert!(table.rows[2].cells[0].blocks.is_empty());
}

#[test]
fn promotes_fixed_columns_holding_natural_width_cells() {
    let source = r#"\documentclass{article}
\begin{document}
\begin{tabular}{p{2cm}p{1cm}p{3cm}}
\multirow{1}{*}{CV} & \multicolumn{1}{l}{Label} & \multicolumn{1}{r}{Value} \\
A & \multicolumn{1}{c}{Center} & B \\
\end{tabular}

\begin{tabular}{p{2cm}p{3cm}}
\multirow{2}{*}{2014--2018} & Thesis \\
 & Continuation \\
\end{tabular}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let tables = tables(&document);
    assert_eq!(tables.len(), 2);
    assert_eq!(
        tables[0].columns[0].width,
        ColumnWidth::Twips(Twips::from_mm(20.0))
    );
    assert_eq!(tables[0].columns[1].width, ColumnWidth::Weight(1));
    assert_eq!(tables[0].columns[2].width, ColumnWidth::Weight(1));
    assert_eq!(tables[1].columns[0].width, ColumnWidth::Weight(1));
    assert_eq!(
        tables[1].columns[1].width,
        ColumnWidth::Twips(Twips::from_mm(30.0))
    );
}

#[test]
fn consumes_local_table_and_paragraph_setup_lines() {
    let source = r#"\documentclass{article}
\begin{document}
{\def\arraystretch{1.5}\tabcolsep=0pt
\begin{tabular}{p{2cm}p{2cm}}
A & B \\
\end{tabular}%
}
\leftskip-0.13in
\begin{enumerate}
  \leftskip-0.13in
  \item First
\end{enumerate}
After.
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    assert_eq!(tables(&document).len(), 1);
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("After."), "{all_text:?}");
    assert!(all_text.contains("First"), "{all_text:?}");
    assert!(!all_text.contains("1.5"), "{all_text:?}");
    assert!(!all_text.contains("0pt"), "{all_text:?}");
    assert!(!all_text.contains("-0.13in"), "{all_text:?}");
}

#[test]
fn applies_table_row_and_cell_backgrounds() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage[table]{xcolor}
\begin{document}
\begin{tabular}{cc}
\rowcolor{red}
A & B \\
\multicolumn{2}{l}{\cellcolor[HTML]{DDFFFF}Criação} \\
\rowcolor{Gainsboro!60}
C & \cellcolor[HTML]{00FF00}D \\
\end{tabular}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let tables = tables(&document);
    let table = tables.last().expect("table");
    assert_eq!(table.rows.len(), 3);
    assert_eq!(table.rows[0].cells[0].shading, Some(rgb(255, 0, 0)));
    assert_eq!(table.rows[0].cells[1].shading, Some(rgb(255, 0, 0)));
    assert_eq!(table.rows[1].cells[0].span, 2);
    assert_eq!(table.rows[1].cells[0].shading, Some(rgb(221, 255, 255)));
    assert_eq!(table.rows[2].cells[0].shading, Some(rgb(234, 234, 234)));
    assert_eq!(table.rows[2].cells[1].shading, Some(rgb(0, 255, 0)));
}

#[test]
fn renders_block_boxes_with_shading_and_borders() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{tcolorbox}[colback=blue, colframe=red, title={Box Title}, coltitle=green]
Box body.
\end{tcolorbox}

\begin{mdframed}[backgroundcolor=lightgray, linecolor=blue]
Framed body.
\end{mdframed}

\begin{framed}
Plain framed.
\end{framed}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let tables = tables(&document);
    assert_eq!(tables.len(), 3);

    let tcolorbox = tables[0];
    assert_eq!(tcolorbox.rows.len(), 2);
    assert_eq!(tcolorbox.rows[0].cells[0].shading, Some(rgb(255, 0, 0)));
    let title = cell_paragraph(&tcolorbox.rows[0].cells[0]);
    assert_eq!(text(title), "Box Title");
    assert_eq!(text_run(title, "Box Title").style.color, rgb(0, 255, 0));
    assert_eq!(tcolorbox.rows[1].cells[0].shading, Some(rgb(0, 0, 255)));
    assert_eq!(
        text(cell_paragraph(&tcolorbox.rows[1].cells[0])),
        "Box body."
    );
    assert_eq!(
        tcolorbox
            .borders
            .outer
            .as_ref()
            .expect("tcolorbox border")
            .color,
        rgb(255, 0, 0)
    );

    let mdframed = tables[1];
    assert_eq!(mdframed.rows.len(), 1);
    assert_eq!(mdframed.rows[0].cells[0].shading, Some(rgb(204, 204, 204)));
    assert_eq!(
        text(cell_paragraph(&mdframed.rows[0].cells[0])),
        "Framed body."
    );
    assert_eq!(
        mdframed
            .borders
            .outer
            .as_ref()
            .expect("mdframed border")
            .color,
        rgb(0, 0, 255)
    );

    let framed = tables[2];
    assert_eq!(framed.rows.len(), 1);
    assert_eq!(framed.rows[0].cells[0].shading, None);
    assert_eq!(
        text(cell_paragraph(&framed.rows[0].cells[0])),
        "Plain framed."
    );
    assert_eq!(
        framed.borders.outer.as_ref().expect("framed border").color,
        Rgba::BLACK
    );
}

#[test]
fn supports_block_boxes_inside_list_items() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{itemize}
\item \begin{tcolorbox}[colback=cyan]Box in item.\end{tcolorbox}
\end{itemize}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let tables = tables(&document);
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].rows[0].cells[0].shading, Some(rgb(0, 255, 255)));
    assert_eq!(
        text(cell_paragraph(&tables[0].rows[0].cells[0])),
        "Box in item."
    );
}

#[test]
fn lays_out_side_by_side_minipages_as_rows() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{minipage}[t]{0.4\textwidth}
Left.
\end{minipage}
\hfill
\begin{minipage}[b]{0.4\textwidth}
Right.
\end{minipage}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let row = document.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Row(row) => Some(row),
            _ => None,
        })
        .expect("minipage row");
    assert_eq!(row.cells.len(), 2);
    assert_eq!(row.cells[0].vertical_align, VerticalAlign::Top);
    assert_eq!(row.cells[1].vertical_align, VerticalAlign::Bottom);
    assert_eq!(row.cells[0].width, row.cells[1].width);
    let cell_text = |cell: &ofdbox_folio_ir::RowCell| {
        cell.blocks
            .iter()
            .find_map(|block| match block {
                Block::Paragraph(paragraph) => Some(text(paragraph)),
                _ => None,
            })
            .expect("cell paragraph")
    };
    assert_eq!(cell_text(&row.cells[0]), "Left.");
    assert_eq!(cell_text(&row.cells[1]), "Right.");
}

#[test]
fn flattens_a_standalone_minipage_into_flow() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{minipage}{0.5\textwidth}
Loose text.
\end{minipage}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let blocks = &document.sections[0].blocks;
    assert!(!blocks.iter().any(|block| matches!(block, Block::Row(_))));
    assert!(blocks.iter().any(
        |block| matches!(block, Block::Paragraph(paragraph) if text(paragraph) == "Loose text.")
    ));
}

#[test]
fn flattens_tall_minipage_rows_to_keep_content_in_flow() {
    let mut source = String::from("\\documentclass{article}\n\\begin{document}\n");
    for _ in 0..2 {
        source.push_str("\\begin{minipage}{0.45\\textwidth}\n");
        for index in 0..70 {
            source.push_str(&format!("tall line {index}\n\n"));
        }
        source.push_str("\\end{minipage}\\hfill\n");
    }
    source.push_str("\\end{document}\n");
    let document = read_latex(&source, &LatexOptions::default());
    assert!(document.report.diagnostics.is_empty());
    let blocks = &document.sections[0].blocks;
    assert!(!blocks.iter().any(|block| matches!(block, Block::Row(_))));
    assert!(blocks.iter().any(
        |block| matches!(block, Block::Paragraph(paragraph) if text(paragraph) == "tall line 0")
    ));
}

#[test]
fn anchors_a_wrapped_float_after_the_next_paragraph() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{wrapfigure}{l}{0.4\textwidth}
Figure body.
\end{wrapfigure}
Following text.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let blocks = &document.sections[0].blocks;
    let paragraph_index = blocks
        .iter()
        .position(|block| matches!(block, Block::Paragraph(paragraph) if text(paragraph) == "Following text."))
        .expect("following paragraph");
    let floating_index = blocks
        .iter()
        .position(|block| matches!(block, Block::Floating(_)))
        .expect("wrapped float");
    assert!(floating_index > paragraph_index);
    let Block::Floating(floating) = &blocks[floating_index] else {
        panic!("not a floating object");
    };
    assert_eq!(floating.wrap, ofdbox_folio_ir::WrapMode::Square);
    assert_eq!(
        floating.position_from,
        (
            ofdbox_folio_ir::PositionFrom::Paragraph,
            ofdbox_folio_ir::PositionFrom::Paragraph
        )
    );
    assert_eq!(floating.align, Some(Align::Left));
    assert!(floating.width.is_some());
    let Block::Paragraph(figure) = floating.block.as_ref() else {
        panic!("wrapfigure paragraph");
    };
    assert_eq!(text(figure), "Figure body.");
}

#[test]
fn parses_tabularx_and_longtable_environments() {
    let source = r#"\documentclass{article}
\begin{document}
\begin{tabularx}{\textwidth}{lX}
A & B \\
\end{tabularx}
\begin{longtable}{lc}
\toprule
H1 & H2 \\
\midrule
C1 & C2 \\
\bottomrule
\end{longtable}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let tables = tables(&document);
    assert_eq!(tables.len(), 2);
    assert!(matches!(tables[0].width, TableWidth::Twips(_)));
    assert!(!tables[0].autofit);
    assert_eq!(tables[1].width, TableWidth::Auto);
    assert!(tables[1].autofit);
    assert_eq!(tables[0].columns.len(), 2);
    assert_eq!(tables[1].columns.len(), 2);
    assert_eq!(tables[1].header_rows, 1);
    assert_eq!(tables[1].rows.len(), 2);
}

#[test]
fn parses_nested_lists_with_depth_styles() {
    let source = r#"\documentclass{article}
\begin{document}
\begin{enumerate}[label=(\Alph*)]
\item First
\begin{itemize}
\item Nested
\begin{enumerate}[label=(\arabic*)]
\item Deep
\end{enumerate}
\end{itemize}
\item Second
\end{enumerate}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec!["(A) First", "– Nested", "(1) Deep", "(B) Second"]
    );
}

#[test]
fn parses_same_environment_nested_lists() {
    let source = r#"\documentclass{article}
\begin{document}
\begin{itemize}
\item Outer
\begin{itemize}
\item Inner
\end{itemize}
\item Next
\end{itemize}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["• Outer", "– Inner", "• Next"]);
}

#[test]
fn parses_enumitem_labels_resume_and_descriptions() {
    let source = r#"\documentclass{article}
\setlist[enumerate]{label=(\roman*)}
\begin{document}
\begin{enumerate}[start=3]
\item Three
\item Four
\end{enumerate}
\begin{enumerate}[resume]
\item Five
\end{enumerate}
\begin{enumerate}[(a)]
\item Legacy A
\item[Custom] Override
\end{enumerate}
\begin{description}
\item[Term] Body
\end{description}
\end{document}
"#;
    let document = read_latex(source, &LatexOptions::default());
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec![
            "(iii) Three",
            "(iv) Four",
            "(v) Five",
            "(a) Legacy A",
            "Custom Override",
            "Term Body"
        ]
    );
}

#[test]
fn includes_files_recursively_with_preamble_macros_and_relative_images() {
    let directory = image_test_dir("includes");
    let chapters = directory.join("chapters");
    std::fs::create_dir_all(&chapters).expect("create chapters");
    std::fs::write(
        directory.join("macros.tex"),
        r#"\newcommand{\term}{included term}"#,
    )
    .expect("write macros");
    std::fs::write(
        chapters.join("one.tex"),
        r#"One body with \term.
\input{deep}
\includegraphics[width=2cm]{pic}
"#,
    )
    .expect("write one");
    std::fs::write(chapters.join("deep.tex"), "Deep body.").expect("write deep");
    std::fs::write(chapters.join("two.tex"), "Two body.").expect("write two");
    std::fs::write(chapters.join("pic.png"), TINY_PNG).expect("write pic");
    let main = r#"\documentclass{article}
\input macros
\begin{document}
\section{Main}
\input{chapters/one}
\include{chapters/two}
\end{document}
"#;
    let path = directory.join("main.tex");
    std::fs::write(&path, main).expect("write main");
    let document = read_latex_path(&path, LatexOptions::default()).expect("read main");
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("One body with included term"),
        "{all_text}"
    );
    assert!(all_text.contains("Deep body"), "{all_text}");
    assert!(all_text.contains("Two body"), "{all_text}");
    assert_eq!(
        first_image_size(&document),
        Some((Twips::from_mm(20.0), Twips::from_mm(10.0)))
    );
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("include")),
        "{:?}",
        document.report.diagnostics
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn reports_missing_recursive_and_too_deep_includes() {
    let directory = image_test_dir("includes-errors");
    let main = directory.join("main.tex");
    std::fs::write(
        &main,
        r#"\documentclass{article}
\begin{document}
\input{missing}
\input{loop}
\end{document}
"#,
    )
    .expect("write main");
    std::fs::write(directory.join("loop.tex"), r#"\input{loop}"#).expect("write loop");
    let document = read_latex_path(&main, LatexOptions::default()).expect("read main");
    let messages = document
        .report
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect::<Vec<_>>();
    assert!(
        messages.iter().any(|message| message.contains("not found")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("recursive LaTeX include")),
        "{messages:?}"
    );

    for index in 0..18 {
        let next = if index == 17 {
            String::new()
        } else {
            format!("\\input{{depth{}}}", index + 1)
        };
        std::fs::write(directory.join(format!("depth{index}.tex")), next)
            .expect("write depth file");
    }
    std::fs::write(
        directory.join("deep.tex"),
        r#"\documentclass{article}
\begin{document}
\input{depth0}
\end{document}
"#,
    )
    .expect("write deep main");
    let deep = read_latex_path(directory.join("deep.tex"), LatexOptions::default())
        .expect("read deep main");
    assert!(
        deep.report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("depth limit")),
        "{:?}",
        deep.report.diagnostics
    );

    let sized_main = directory.join("sized-main.tex");
    std::fs::write(directory.join("big.tex"), "x".repeat(4_000_001)).expect("write big file");
    std::fs::write(
        &sized_main,
        r#"\documentclass{article}
\begin{document}
\input{big}
\end{document}
"#,
    )
    .expect("write sized main");
    let sized = read_latex_path(&sized_main, LatexOptions::default()).expect("read sized main");
    assert!(
        sized
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("size limit")),
        "{:?}",
        sized.report.diagnostics
    );

    let ignored = read_latex(
        r#"\documentclass{article}
\begin{document}
% \input{missing}
\begin{verbatim}
\input{missing}
\end{verbatim}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(
        ignored
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("LaTeX include")),
        "{:?}",
        ignored.report.diagnostics
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn applies_document_class_geometry_and_font_size() {
    let landscape = read_latex(
        r#"\documentclass[11pt,landscape]{article}\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    let setup = landscape.sections[0].setup;
    assert_eq!(setup.width, Twips::from_mm(297.0));
    assert_eq!(setup.height, Twips::from_mm(210.0));
    assert_eq!(setup.margins.top, Twips::from_mm(44.0));
    assert_eq!(
        landscape.styles.default_character.size,
        Twips::from_pt(11.0)
    );

    let geometry = read_latex(
        r#"\documentclass{article}
\usepackage[margin=2cm]{geometry}
\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    let setup = geometry.sections[0].setup;
    assert_eq!(
        setup.margins,
        ofdbox_folio_ir::Margins::uniform(Twips::from_mm(20.0))
    );
    assert_eq!(geometry.styles.default_character.size, Twips::from_pt(10.0));

    let columns = read_latex(
        r#"\documentclass[twocolumn]{article}\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    let setup = columns.sections[0].setup;
    assert_eq!(setup.columns, 2);
    assert_eq!(setup.margins.left.to_mm().round() as i64, 25);

    let beamer = read_latex(
        r#"\documentclass{beamer}\begin{document}\begin{frame}x\end{frame}\end{document}"#,
        &LatexOptions::default(),
    );
    let setup = beamer.sections[0].setup;
    assert_eq!(setup.width, Twips::from_mm(128.0));
    assert_eq!(setup.height, Twips::from_mm(96.0));
    assert_eq!(
        setup.margins,
        ofdbox_folio_ir::Margins::uniform(Twips::from_mm(10.0))
    );

    let wide = read_latex(
        r#"\documentclass[aspectratio=169]{beamer}\begin{document}\begin{frame}x\end{frame}\end{document}"#,
        &LatexOptions::default(),
    );
    let setup = wide.sections[0].setup;
    assert_eq!(setup.width, Twips::from_mm(160.0));
    assert_eq!(setup.height, Twips::from_mm(90.0));
}

#[test]
fn keeps_subfigures_in_one_row_across_hfill() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{figure}
\begin{subfigure}{0.4\textwidth}Left\end{subfigure}
\hfill
\begin{subfigure}{0.4\textwidth}Right\end{subfigure}
\end{figure}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let rows = document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .filter_map(|block| match block {
            Block::Row(row) => Some(row),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cells.len(), 2);
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("hfill"))
    );
}

#[test]
fn wraps_subfigures_that_exceed_the_row_width() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{figure}
\begin{subfigure}{0.4\textwidth}A\end{subfigure}
\begin{subfigure}{0.4\textwidth}B\end{subfigure}
\begin{subfigure}{0.4\textwidth}C\end{subfigure}
\end{figure}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let rows = document
        .sections
        .iter()
        .flat_map(|section| section.blocks.iter())
        .filter_map(|block| match block {
            Block::Row(row) => Some(row),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].cells.len(), 2);
    assert_eq!(rows[1].cells.len(), 1);
}

#[test]
fn applies_default_article_page_number_footer_and_page_styles() {
    let article = read_latex(
        r#"\documentclass{article}
\begin{document}
Body
\end{document}
"#,
        &LatexOptions::default(),
    );
    let footer = article.sections[0]
        .footers
        .default
        .as_ref()
        .expect("article footer");
    let paragraph = footer
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("footer paragraph");
    assert_eq!(paragraph.style.align, Align::Center);
    assert!(paragraph.runs.iter().any(|run| {
        matches!(
            run,
            Inline::Field(field) if field.kind == FieldKind::PageNumber
        )
    }));

    let empty = read_latex(
        r#"\documentclass{article}
\pagestyle{empty}
\begin{document}
Body
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(empty.sections[0].footers.default.is_none());
    assert!(
        empty
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.message != "unsupported LaTeX page style: empty")
    );

    let book_plain = read_latex(
        r#"\documentclass{book}
\pagestyle{plain}
\begin{document}
Body
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(book_plain.sections[0].footers.default.is_some());
    let book = read_latex(
        r#"\documentclass{book}
\begin{document}
Body
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(book.sections[0].footers.default.is_none());

    let headings = read_latex(
        r#"\documentclass{article}
\pagestyle{headings}
\begin{document}
Body
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(headings.sections[0].footers.default.is_none());
    assert!(
        headings
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.message == "unsupported LaTeX page style: headings" })
    );
}

#[test]
fn uses_class_baseline_spacing_and_article_title_typography() {
    for (options, title_pt, detail_pt, baseline_pt) in [
        ("10pt", 17.28, 12.0, 12.0),
        ("11pt", 17.28, 12.0, 13.6),
        ("12pt", 20.74, 14.4, 14.5),
    ] {
        let source = format!(
            "\\documentclass[{options}]{{article}}\n\
             \\title{{Title}}\n\
             \\author{{Author}}\n\
             \\date{{2026}}\n\
             \\begin{{document}}\n\
             \\maketitle\n\
             Hello world.\n\
             \\section*{{Intro}}\n\
             \\end{{document}}\n"
        );
        let document = read_latex(&source, &LatexOptions::default());
        let paragraphs = paragraphs(&document);
        let find = |needle: &str| {
            paragraphs
                .iter()
                .find(|paragraph| text(paragraph) == needle)
                .unwrap_or_else(|| panic!("missing paragraph {needle}"))
        };
        let style_of = |paragraph: &Paragraph| match paragraph.runs.first() {
            Some(Inline::Text(run)) => run.style.clone(),
            _ => panic!("paragraph has no text run: {}", text(paragraph)),
        };
        let title = style_of(find("Title"));
        assert_eq!(title.size, Twips::from_pt(title_pt), "{options} title size");
        assert!(!title.bold, "{options} title weight");
        assert_eq!(
            style_of(find("Author")).size,
            Twips::from_pt(detail_pt),
            "{options} author size"
        );
        assert_eq!(
            style_of(find("2026")).size,
            Twips::from_pt(detail_pt),
            "{options} date size"
        );
        let body = find("Hello world.");
        assert_eq!(
            body.style.line_spacing,
            LineSpacing::Exact(Twips::from_pt(baseline_pt)),
            "{options} body line spacing"
        );
        let heading = find("Intro");
        assert_eq!(
            heading.style.line_spacing,
            LineSpacing::MultipleEm(1.0),
            "{options} heading line spacing"
        );
    }
}

#[test]
fn applies_class_paragraph_indent_and_noindent() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
Opening.

\section{Intro}
After heading.

Second paragraph.

\noindent No indent.

\noindent
Own line.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    let find = |needle: &str| {
        paragraphs
            .iter()
            .find(|paragraph| text(paragraph) == needle)
            .unwrap_or_else(|| panic!("missing paragraph {needle}"))
    };
    assert_eq!(find("Opening.").style.first_line_indent, Twips::ZERO);
    assert_eq!(find("Opening.").style.space_after, Twips::ZERO);
    assert_eq!(find("After heading.").style.first_line_indent, Twips::ZERO);
    assert_eq!(
        find("Second paragraph.").style.first_line_indent,
        Twips::from_pt(15.0)
    );
    assert_eq!(find("Second paragraph.").style.space_after, Twips::ZERO);
    assert_eq!(find("No indent.").style.first_line_indent, Twips::ZERO);
    assert_eq!(find("Own line.").style.first_line_indent, Twips::ZERO);
}

#[test]
fn uses_class_paragraph_indent_defaults_for_size_and_columns() {
    for (class_options, indent_pt) in [
        ("10pt", 15.0),
        ("11pt", 17.0),
        ("12pt", 18.0),
        ("10pt,twocolumn", 10.0),
        ("11pt,twocolumn", 11.0),
        ("12pt,twocolumn", 12.0),
    ] {
        let source = format!(
            "\\documentclass[{class_options}]{{article}}\n\
             \\begin{{document}}\n\
             First.\n\n\
             Second.\n\
             \\end{{document}}\n"
        );
        let document = read_latex(&source, &LatexOptions::default());
        let paragraphs = paragraphs(&document);
        assert_eq!(paragraphs.len(), 2, "{class_options}");
        assert_eq!(
            paragraphs[1].style.first_line_indent,
            Twips::from_pt(indent_pt),
            "{class_options}"
        );
    }
}

#[test]
fn keeps_paragraph_defaults_for_nonstandard_class_aliases() {
    let document = read_latex(
        r#"\documentclass{amsart}
\begin{document}
First.

Second.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    assert_eq!(paragraphs.len(), 2);
    assert_eq!(paragraphs[0].style.first_line_indent, Twips::ZERO);
    assert_eq!(paragraphs[1].style.first_line_indent, Twips::ZERO);
    assert_eq!(paragraphs[1].style.space_after, Twips::from_pt(6.0));
}

#[test]
fn parses_preamble_paragraph_length_overrides() {
    let document = read_latex(
        r#"\documentclass[11pt]{article}
\setlength{\parindent}{6pt}
\setlength\parskip{4pt plus 2pt minus 1pt}
\begin{document}
First.

Second.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    assert_eq!(paragraphs.len(), 2);
    assert_eq!(paragraphs[0].style.first_line_indent, Twips::ZERO);
    assert_eq!(paragraphs[1].style.first_line_indent, Twips::from_pt(6.0));
    assert_eq!(paragraphs[0].style.space_after, Twips::from_pt(4.0));
    assert_eq!(paragraphs[1].style.space_after, Twips::from_pt(4.0));
}

#[test]
fn parses_zero_paragraph_length_overrides() {
    let document = read_latex(
        r#"\documentclass{article}
\setlength{\parindent}{6pt}
\setlength{\parindent}{0pt}
\setlength{\parskip}{4pt}
\setlength{\parskip}{0pt}
\begin{document}
First.

Second.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    assert_eq!(paragraphs.len(), 2);
    assert_eq!(paragraphs[1].style.first_line_indent, Twips::ZERO);
    assert_eq!(paragraphs[0].style.space_after, Twips::ZERO);
    assert_eq!(paragraphs[1].style.space_after, Twips::ZERO);
}

#[test]
fn treats_section_environment_as_a_numbered_heading() {
    let document = read_latex(
        r#"\documentclass[12pt]{article}
\begin{document}
\begin{section} {Proof-A-Day, January 16}
{\bf Claim:} Body text.
\end{section}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let heading = paragraphs(&document)
        .into_iter()
        .find(|paragraph| paragraph.heading_level == Some(1))
        .expect("numbered section heading");
    assert_eq!(text(heading), "1 Proof-A-Day, January 16");
    assert!(document.report.diagnostics.is_empty());
    let body = paragraphs(&document)
        .into_iter()
        .find(|paragraph| text(paragraph).contains("Body text."))
        .expect("section body");
    assert!(body.heading_level.is_none());
    assert!(text_run(body, "Claim:").style.bold);
}

#[test]
fn applies_font_size_and_shape_declarations_with_group_scope() {
    let document = read_latex(
        r#"\documentclass[12pt]{article}
\begin{document}
\begin{center}
\Large Linear Algebra: Proofs
\end{center}
Normal {\bf Claim:} rest {\large Large} normal.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let all = paragraphs(&document);
    assert!(document.report.diagnostics.is_empty());
    let title = all
        .iter()
        .find(|paragraph| text(paragraph) == "Linear Algebra: Proofs")
        .expect("centered title");
    assert_eq!(title.style.align, Align::Center);
    assert_eq!(
        text_run(title, "Linear Algebra: Proofs").style.size,
        Twips::from_pt(17.28)
    );

    let body = all
        .iter()
        .find(|paragraph| text(paragraph).contains("Claim:"))
        .expect("body paragraph");
    assert!(!text_run(body, "Normal ").style.bold);
    assert_eq!(text_run(body, "Normal ").style.size, Twips::from_pt(12.0));
    assert!(text_run(body, "Claim:").style.bold);
    assert_eq!(text_run(body, "Claim:").style.size, Twips::from_pt(12.0));
    assert!(!text_run(body, " rest ").style.bold);
    assert_eq!(text_run(body, "Large").style.size, Twips::from_pt(14.4));
    assert_eq!(text_run(body, " normal.").style.size, Twips::from_pt(12.0));
}

#[test]
fn applies_textcolor_color_declarations_and_named_color_mixes() {
    let document = read_latex(
        r#"\documentclass{article}
\definecolor{brand}{RGB}{10,20,30}
\definecolor{fade}{gray}{.5}
\definecolor{web}{HTML}{336699}
\begin{document}
Normal {\color{red}Red} normal \textcolor{blue}{Blue} normal.

\textcolor{gray}{Gray} \textcolor{black!90}{Dark} \textcolor{red!80!black}{Crimson} \textcolor{brand}{Brand} \textcolor{fade}{Fade} \textcolor{web}{Web} \textcolor[RGB]{1,2,3}{Model}.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let all = paragraphs(&document);
    let first = all
        .iter()
        .find(|paragraph| text(paragraph).starts_with("Normal"))
        .expect("first paragraph");
    assert_eq!(text_run(first, "Normal ").style.color, Rgba::BLACK);
    assert_eq!(text_run(first, "Red").style.color, rgb(255, 0, 0));
    assert_eq!(text_run(first, " normal ").style.color, Rgba::BLACK);
    assert_eq!(text_run(first, "Blue").style.color, rgb(0, 0, 255));
    assert_eq!(text_run(first, " normal.").style.color, Rgba::BLACK);

    let second = all
        .iter()
        .find(|paragraph| text(paragraph).starts_with("Gray"))
        .expect("second paragraph");
    assert_eq!(text_run(second, "Gray").style.color, rgb(128, 128, 128));
    assert_eq!(text_run(second, "Dark").style.color, rgb(25, 25, 25));
    assert_eq!(text_run(second, "Crimson").style.color, rgb(204, 0, 0));
    assert_eq!(text_run(second, "Brand").style.color, rgb(10, 20, 30));
    assert_eq!(text_run(second, "Fade").style.color, rgb(128, 128, 128));
    assert_eq!(text_run(second, "Web").style.color, rgb(51, 102, 153));
    assert_eq!(text_run(second, "Model").style.color, rgb(1, 2, 3));
}

#[test]
fn applies_textcolor_in_fancy_footer() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyfoot[C]{\textcolor{gray}{Material}}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let footer = document.sections[0]
        .footers
        .default
        .as_ref()
        .expect("fancy footer");
    let Block::Table(table) = &footer.blocks[0] else {
        panic!("footer table");
    };
    let paragraph = cell_paragraph(&table.rows[0].cells[1]);
    assert_eq!(text(paragraph), "Material");
    assert_eq!(
        text_run(paragraph, "Material").style.color,
        rgb(128, 128, 128)
    );
}

#[test]
fn applies_sectsty_heading_fonts_and_titleformat_styles() {
    let document = read_latex(
        r#"\documentclass[12pt]{article}
\definecolor{headingred}{RGB}{10,20,30}
\setsansfont{Test Sans}
\sectionfont{\color{headingred}\usefont{OT1}{lmss}{b}{n}\Large}
\titleformat*{\subsection}{\normalsize\itshape\mdseries\color{blue}}
\titleformat{\subsubsection}{\normalsize\itshape\mdseries\color{green}}{\thesubsubsection}{1em}{}
\begin{document}
\section{Colored Heading}
\subsection{Italic Heading}
\subsubsection{Green Heading}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let all = paragraphs(&document);
    let section = all
        .iter()
        .find(|paragraph| paragraph.heading_level == Some(1))
        .expect("section heading");
    assert_eq!(text(section), "1 Colored Heading");
    let run = text_run(section, "1 Colored Heading");
    assert_eq!(run.style.size, Twips::from_pt(17.28));
    assert_eq!(run.style.color, rgb(10, 20, 30));
    assert_eq!(run.style.family.name, "Test Sans");
    assert!(run.style.bold);
    assert!(!run.style.italic);

    let subsection = all
        .iter()
        .find(|paragraph| paragraph.heading_level == Some(2))
        .expect("subsection heading");
    assert_eq!(text(subsection), "1.1 Italic Heading");
    let run = text_run(subsection, "1.1 Italic Heading");
    assert_eq!(run.style.size, Twips::from_pt(12.0));
    assert_eq!(run.style.color, rgb(0, 0, 255));
    assert!(!run.style.bold);
    assert!(run.style.italic);

    let subsubsection = all
        .iter()
        .find(|paragraph| paragraph.heading_level == Some(3))
        .expect("subsubsection heading");
    assert_eq!(text(subsubsection), "1.1.1 Green Heading");
    let run = text_run(subsubsection, "1.1.1 Green Heading");
    assert_eq!(run.style.color, rgb(0, 255, 0));
    assert!(run.style.italic);
}

#[test]
fn maps_sectsty_styles_to_chapter_class_heading_levels() {
    let document = read_latex(
        r#"\documentclass{report}
\sectionfont{\color{red}}
\begin{document}
\chapter{Chapter}
\section{Section}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let all = paragraphs(&document);
    let chapter = all
        .iter()
        .find(|paragraph| paragraph.heading_level == Some(1))
        .expect("chapter heading");
    let chapter_run = text_run(chapter, "1 Chapter");
    assert_eq!(chapter_run.style.color, Rgba::BLACK);
    let section = all
        .iter()
        .find(|paragraph| paragraph.heading_level == Some(2))
        .expect("section heading");
    let section_run = text_run(section, "1.1 Section");
    assert_eq!(section_run.style.color, rgb(255, 0, 0));
}

#[test]
fn applies_fontsize_usefont_and_small_caps_approximation() {
    let document = read_latex(
        r#"\documentclass[12pt]{article}
\setsansfont{Test Sans}
\begin{document}
{\fontsize{17}{20}\selectfont Large}

{\usefont{OT1}{lmss}{b}{it}Sans}

\textsc{Hello} {\scshape World}

Normal after.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.report.diagnostics.is_empty());
    let all = paragraphs(&document);
    let large = all
        .iter()
        .find(|paragraph| text(paragraph) == "Large")
        .expect("fontsize text");
    assert_eq!(text_run(large, "Large").style.size, Twips::from_pt(17.0));

    let sans = all
        .iter()
        .find(|paragraph| text(paragraph) == "Sans")
        .expect("usefont text");
    let run = text_run(sans, "Sans");
    assert_eq!(run.style.family.name, "Test Sans");
    assert!(run.style.bold);
    assert!(run.style.italic);

    let small_caps = all
        .iter()
        .find(|paragraph| text(paragraph) == "HELLO WORLD")
        .expect("small caps text");
    assert_eq!(text_run(small_caps, "H").style.size, Twips::from_pt(12.0));
    assert_eq!(text_run(small_caps, "ELLO").style.size, Twips::from_pt(9.6));
    assert_eq!(text_run(small_caps, "W").style.size, Twips::from_pt(12.0));
    assert_eq!(text_run(small_caps, "ORLD").style.size, Twips::from_pt(9.6));

    let after = all
        .iter()
        .find(|paragraph| text(paragraph) == "Normal after.")
        .expect("text after small caps");
    assert_eq!(
        text_run(after, "Normal after.").style.size,
        Twips::from_pt(12.0)
    );
}

#[test]
fn applies_titlesec_package_options_to_headings() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage[bf,sf,center]{titlesec}
\begin{document}
\section*{Centered heading}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    let heading = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Centered heading")
        .expect("heading");
    assert_eq!(text(heading), "Centered heading");
    assert_eq!(heading.style.align, Align::Center);
    let (family, bold) = heading
        .runs
        .iter()
        .find_map(|inline| match inline {
            Inline::Text(run) => Some((run.style.family.name.as_str(), run.style.bold)),
            _ => None,
        })
        .expect("heading text run");
    assert_eq!(family, "Arial");
    assert!(bold);
    let body = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Body.")
        .expect("body paragraph");
    assert_eq!(body.style.align, Align::Left);
}

#[test]
fn applies_titlesec_family_series_shape_and_alignment_options() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage[sf,rm,md,raggedleft,it]{titlesec}
\begin{document}
\section*{Title}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let heading = paragraphs(&document)
        .into_iter()
        .find(|paragraph| text(paragraph) == "Title")
        .expect("heading");
    assert_eq!(heading.style.align, Align::Right);
    let run = heading
        .runs
        .iter()
        .find_map(|inline| match inline {
            Inline::Text(run) => Some(run),
            _ => None,
        })
        .expect("heading text run");
    assert_eq!(
        run.style.family.name,
        document.styles.default_character.family.name
    );
    assert!(!run.style.bold);
    assert!(run.style.italic);
}

#[test]
fn applies_fancyhdr_slots_page_fields_and_rules() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhead[L]{\fancyplain{plain}{\textbf{Left}}}
\fancyhead[R]{Right}
\fancyfoot[C]{\thepage}
\renewcommand{\headrulewidth}{1.5pt}
\renewcommand{\footrulewidth}{0.75pt}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let header = document.sections[0]
        .headers
        .default
        .as_ref()
        .expect("fancy header");
    let Block::Table(header_table) = &header.blocks[0] else {
        panic!("header table");
    };
    assert_eq!(header_table.rows[0].cells.len(), 3);
    let header_cells = &header_table.rows[0].cells;
    let left = cell_paragraph(&header_cells[0]);
    assert_eq!(text(left), "Left");
    assert_eq!(left.style.align, Align::Left);
    assert!(
        left.runs.iter().any(
            |inline| matches!(inline, Inline::Text(run) if run.text == "Left" && run.style.bold)
        )
    );
    assert_eq!(text(cell_paragraph(&header_cells[1])), "");
    let right = cell_paragraph(&header_cells[2]);
    assert_eq!(text(right), "Right");
    assert_eq!(right.style.align, Align::Right);
    assert_eq!(
        header_cells[0]
            .borders
            .bottom
            .as_ref()
            .expect("header rule")
            .width,
        Twips::from_pt(1.5)
    );

    let footer = document.sections[0]
        .footers
        .default
        .as_ref()
        .expect("fancy footer");
    let Block::Table(footer_table) = &footer.blocks[0] else {
        panic!("footer table");
    };
    let footer_cells = &footer_table.rows[0].cells;
    let center = cell_paragraph(&footer_cells[1]);
    assert_eq!(center.style.align, Align::Center);
    assert!(center.runs.iter().any(
        |inline| matches!(inline, Inline::Field(field) if field.kind == FieldKind::PageNumber)
    ));
    assert_eq!(
        footer_cells[0]
            .borders
            .top
            .as_ref()
            .expect("footer rule")
            .width,
        Twips::from_pt(0.75)
    );
}

#[test]
fn applies_fancyhdr_even_odd_and_area_filters() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhf[HC]{Header Center}
\fancyhf[FC]{Footer Center}
\fancyhf[LE]{Even Left}
\fancyhead[RO]{Odd Right}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let section = &document.sections[0];
    assert!(section.setup.even_and_odd_headers);

    let header_default = area_cells(section.headers.default.as_ref().expect("odd header"));
    assert_eq!(text(cell_paragraph(&header_default[0])), "");
    assert_eq!(text(cell_paragraph(&header_default[1])), "Header Center");
    assert_eq!(text(cell_paragraph(&header_default[2])), "Odd Right");
    let header_even = area_cells(section.headers.even.as_ref().expect("even header"));
    assert_eq!(text(cell_paragraph(&header_even[0])), "Even Left");
    assert_eq!(text(cell_paragraph(&header_even[1])), "Header Center");
    assert_eq!(text(cell_paragraph(&header_even[2])), "");

    let footer_default = area_cells(section.footers.default.as_ref().expect("odd footer"));
    assert_eq!(text(cell_paragraph(&footer_default[0])), "");
    assert_eq!(text(cell_paragraph(&footer_default[1])), "Footer Center");
    assert_eq!(text(cell_paragraph(&footer_default[2])), "");
    let footer_even = area_cells(section.footers.even.as_ref().expect("even footer"));
    assert_eq!(text(cell_paragraph(&footer_even[0])), "Even Left");
    assert_eq!(text(cell_paragraph(&footer_even[1])), "Footer Center");
    assert_eq!(text(cell_paragraph(&footer_even[2])), "");
}

#[test]
fn applies_parity_only_fancy_slots_to_all_zones() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhead[E]{Even}
\fancyhead[O]{Odd}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let section = &document.sections[0];
    assert!(section.setup.even_and_odd_headers);
    let header_default = area_cells(section.headers.default.as_ref().expect("odd header"));
    let header_even = area_cells(section.headers.even.as_ref().expect("even header"));
    for cell in header_default {
        assert_eq!(text(cell_paragraph(cell)), "Odd");
    }
    for cell in header_even {
        assert_eq!(text(cell_paragraph(cell)), "Even");
    }
}

#[test]
fn applies_first_page_fancy_and_plain_styles() {
    let empty = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\title{Title}
\author{Author}
\fancyhead[L]{Header}
\fancyfoot[C]{\thepage}
\pagestyle{fancy}
\begin{document}
\maketitle
\thispagestyle{empty}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let section = &empty.sections[0];
    assert!(
        section
            .headers
            .first
            .as_ref()
            .expect("first header")
            .blocks
            .is_empty()
    );
    assert!(
        section
            .footers
            .first
            .as_ref()
            .expect("first footer")
            .blocks
            .is_empty()
    );
    let header_default = area_cells(section.headers.default.as_ref().expect("fancy header"));
    assert_eq!(text(cell_paragraph(&header_default[0])), "Header");
    let footer_default = area_cells(section.footers.default.as_ref().expect("fancy footer"));
    assert!(
        cell_paragraph(&footer_default[1])
            .runs
            .iter()
            .any(|inline| {
                matches!(inline, Inline::Field(field) if field.kind == FieldKind::PageNumber)
            })
    );

    let plain = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhead[L]{Header}
\pagestyle{fancy}
\thispagestyle{plain}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let section = &plain.sections[0];
    assert!(
        section
            .headers
            .first
            .as_ref()
            .expect("first plain header")
            .blocks
            .is_empty()
    );
    let footer_first = section.footers.first.as_ref().expect("first plain footer");
    assert!(footer_first
        .blocks
        .iter()
        .any(|block| matches!(block, Block::Paragraph(paragraph) if paragraph.runs.iter().any(|inline| matches!(inline, Inline::Field(field) if field.kind == FieldKind::PageNumber)))));
    let header_default = area_cells(section.headers.default.as_ref().expect("fancy header"));
    assert_eq!(text(cell_paragraph(&header_default[0])), "Header");

    let empty_body = read_latex(
        r#"\documentclass{article}
\begin{document}
\pagestyle{empty}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(empty_body.sections[0].footers.default.is_none());
}

#[test]
fn applies_named_fancy_pagestyles_and_short_header_commands() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancypagestyle{CVfooter}{
  \lhead{Header left}
  \rhead{Header right}
  \lfoot{Foot left}
  \rfoot{\thepage}
  \renewcommand{\headrulewidth}{0pt}
}
\pagestyle{CVfooter}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let header = document.sections[0]
        .headers
        .default
        .as_ref()
        .expect("named fancy header");
    let Block::Table(header_table) = &header.blocks[0] else {
        panic!("header table");
    };
    let header_cells = &header_table.rows[0].cells;
    assert_eq!(text(cell_paragraph(&header_cells[0])), "Header left");
    assert_eq!(text(cell_paragraph(&header_cells[2])), "Header right");
    assert!(header_cells[0].borders.bottom.is_none());

    let footer = document.sections[0]
        .footers
        .default
        .as_ref()
        .expect("named fancy footer");
    let Block::Table(footer_table) = &footer.blocks[0] else {
        panic!("footer table");
    };
    let footer_cells = &footer_table.rows[0].cells;
    assert_eq!(text(cell_paragraph(&footer_cells[0])), "Foot left");
    assert!(cell_paragraph(&footer_cells[2]).runs.iter().any(
        |inline| matches!(inline, Inline::Field(field) if field.kind == FieldKind::PageNumber)
    ));
}

#[test]
fn captures_page_marks_and_header_mark_fields() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhead[L]{\rightmark}
\fancyhead[R]{\leftmark}
\pagestyle{fancy}
\begin{document}
\markboth{First}{First}Alpha.

\markboth{Second}{Second}Beta.

\markright{RightOnly}Gamma.

\markleft{LeftOnly}Delta.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let header = document.sections[0]
        .headers
        .default
        .as_ref()
        .expect("fancy header");
    let Block::Table(header_table) = &header.blocks[0] else {
        panic!("header table");
    };
    let header_cells = &header_table.rows[0].cells;
    assert!(cell_paragraph(&header_cells[0]).runs.iter().any(
        |inline| matches!(inline, Inline::Field(field) if field.kind == FieldKind::RightMark)
    ));
    assert!(
        cell_paragraph(&header_cells[2]).runs.iter().any(
            |inline| matches!(inline, Inline::Field(field) if field.kind == FieldKind::LeftMark)
        )
    );

    let paragraphs = paragraphs(&document);
    let first = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Alpha.")
        .expect("first body paragraph");
    assert!(first.runs.iter().any(|inline| matches!(
        inline,
        Inline::Mark(mark)
            if mark.left.as_deref() == Some("First")
                && mark.right.as_deref() == Some("First")
    )));
    let second = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Beta.")
        .expect("second body paragraph");
    assert!(second.runs.iter().any(|inline| matches!(
        inline,
        Inline::Mark(mark)
            if mark.left.as_deref() == Some("Second")
                && mark.right.as_deref() == Some("Second")
    )));
    let third = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Gamma.")
        .expect("third body paragraph");
    assert!(third.runs.iter().any(|inline| matches!(
        inline,
        Inline::Mark(mark)
            if mark.left.is_none() && mark.right.as_deref() == Some("RightOnly")
    )));
    let fourth = paragraphs
        .iter()
        .find(|paragraph| text(paragraph) == "Delta.")
        .expect("fourth body paragraph");
    assert!(fourth.runs.iter().any(|inline| matches!(
        inline,
        Inline::Mark(mark)
            if mark.left.as_deref() == Some("LeftOnly") && mark.right.is_none()
    )));
}

#[test]
fn clears_fancy_slots_with_fancyhf() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\fancyhead[L]{Left}
\fancyhead[C]{Center}
\fancyhead[R]{Right}
\fancyfoot[C]{\thepage}
\renewcommand{\headrulewidth}{0pt}
\fancyhf{}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(document.sections[0].headers.default.is_none());
    assert!(document.sections[0].footers.default.is_none());
}

#[test]
fn expands_macros_in_fancy_header_and_footer_content() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fancyhdr}
\newcommand{\lefthead}{Course Name}
\newcommand{\footerlabel}{Page}
\fancyhead[L]{\lefthead}
\fancyfoot[C]{\footerlabel}
\pagestyle{fancy}
\begin{document}
Body.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let header = document.sections[0]
        .headers
        .default
        .as_ref()
        .expect("fancy header");
    let Block::Table(header_table) = &header.blocks[0] else {
        panic!("header table");
    };
    assert_eq!(
        text(cell_paragraph(&header_table.rows[0].cells[0])),
        "Course Name"
    );
    let footer = document.sections[0]
        .footers
        .default
        .as_ref()
        .expect("fancy footer");
    let Block::Table(footer_table) = &footer.blocks[0] else {
        panic!("footer table");
    };
    assert_eq!(text(cell_paragraph(&footer_table.rows[0].cells[1])), "Page");
}

#[test]
fn keeps_noindent_content_before_an_environment() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\noindent\begin{tabular}{lc}
Alpha & Beta \\
\end{tabular}
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert!(
        document.sections[0]
            .blocks
            .iter()
            .any(|block| matches!(block, Block::Table(_)))
    );
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(
        texts.iter().all(|value| !value.contains("noindent")),
        "{texts:?}"
    );
}

#[test]
fn applies_fullpage_margins_in_package_order() {
    let fullpage = read_latex(
        r#"\documentclass{article}
\usepackage{fullpage}
\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        fullpage.sections[0].setup.margins,
        Margins::uniform(Twips::from_pt(72.0))
    );

    let centimetres = read_latex(
        r#"\documentclass{article}
\usepackage[cm,empty]{fullpage}
\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        centimetres.sections[0].setup.margins,
        Margins::uniform(Twips::from_mm(15.0))
    );
    assert!(centimetres.sections[0].footers.default.is_none());

    let geometry_after = read_latex(
        r#"\documentclass{article}
\usepackage{fullpage}
\usepackage[margin=2cm]{geometry}
\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        geometry_after.sections[0].setup.margins,
        Margins::uniform(Twips::from_mm(20.0))
    );

    let fullpage_after = read_latex(
        r#"\documentclass{article}
\usepackage[margin=2cm]{geometry}
\usepackage{fullpage}
\begin{document}x\end{document}"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        fullpage_after.sections[0].setup.margins,
        Margins::uniform(Twips::from_pt(72.0))
    );
}

#[test]
fn keeps_page_marks_and_bibliography_print_commands_out_of_body_text() {
    let document = read_latex(
        r#"\documentclass{article}
\newcommand{\entry}[1]{\markboth{#1}{#1}\textbf{#1} entry}
\begin{document}
\entry{Term}

Before \markright{Right} after.

\printbibliography[keyword={Cognition}, heading=none]
\bibliography{refs}
\addbibresource{refs.bib}
\nocite{*}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(all_text.matches("Term").count(), 1, "{all_text}");
    assert!(all_text.contains("Term entry"), "{all_text}");
    for leaked in ["Right", "Cognition", "keyword", "refs", "refs.bib"] {
        assert!(!all_text.contains(leaked), "{all_text}");
    }
    for command in [
        "markboth",
        "markright",
        "printbibliography",
        "bibliography",
        "addbibresource",
        "nocite",
    ] {
        assert!(
            document
                .report
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains(command)),
            "{command}"
        );
    }
}

#[test]
fn expands_today_to_a_class_formatted_date() {
    let document = read_latex(
        r#"\documentclass{article}
\title{Title}
\author{Author}
\date{\today}
\begin{document}
\maketitle
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    let date = paragraphs
        .iter()
        .map(|paragraph| text(paragraph))
        .find(|value| value != "Title" && value != "Author")
        .expect("date paragraph");
    assert!(
        [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ]
        .iter()
        .any(|month| date.starts_with(&format!("{month} "))),
        "unexpected date: {date}"
    );
    assert!(
        date.rsplit(',')
            .next()
            .and_then(|year| year.trim().parse::<i32>().ok())
            .is_some(),
        "date should end with a year: {date}"
    );
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("today"))
    );
}

#[test]
fn strips_utf8_bom_from_main_and_included_files() {
    let directory = image_test_dir("bom");
    let main = directory.join("main.tex");
    std::fs::write(
        &main,
        "\u{feff}\\documentclass{article}\n\\begin{document}\n\\input{chap}\n\\end{document}\n",
    )
    .expect("write main");
    std::fs::write(
        directory.join("chap.tex"),
        "\u{feff}\\begin{enumerate}\n\\item Included\n\\end{enumerate}\n",
    )
    .expect("write chapter");
    let document = read_latex_path(&main, LatexOptions::default()).expect("read main");
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["1. Included"]);
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn text_font_styles_declare_latin_fallbacks() {
    let options = LatexOptions::default();
    let expected = ["Times New Roman", "Arial", "DejaVu Sans", "DejaVu Serif"]
        .map(str::to_owned)
        .to_vec();
    assert_eq!(options.body.family.name, "SimSun");
    assert_eq!(options.code.family.name, "Courier New");
    assert_eq!(options.body.family.fallback, expected);
    assert_eq!(options.code.family.fallback, expected);

    let document = read_latex(
        r#"\documentclass{article}
\usepackage{fontspec}
\setmainfont{Liberation Serif}
\begin{document}
main
\end{document}
"#,
        &options,
    );
    let run = text_run(paragraphs(&document)[0], "main");
    assert_eq!(run.style.family.name, "Liberation Serif");
    assert_eq!(run.style.family.fallback, expected);
}

#[test]
fn applies_font_packages_fontspec_and_heading_sizes() {
    for (package, expected) in [
        ("times", "Times New Roman"),
        ("mathpazo", "Palatino Linotype"),
        ("palatino", "Palatino Linotype"),
        ("lmodern", "Latin Modern Roman"),
        ("fourier", "Utopia"),
        ("libertine", "Linux Libertine"),
        ("ebgaramond", "EB Garamond"),
        ("newtxtext", "Times New Roman"),
    ] {
        let source = format!(
            "\\documentclass{{article}}\\usepackage{{{package}}}\\begin{{document}}x\\end{{document}}"
        );
        let document = read_latex(&source, &LatexOptions::default());
        assert_eq!(
            document.styles.default_character.family.name, expected,
            "{package}"
        );
    }

    let fontspec = read_latex(
        r#"\documentclass{article}
\usepackage{fontspec}
\setmainfont[Ligatures=TeX]{Liberation Serif}
\setsansfont{Arial}
\setmonofont{Courier New}
\begin{document}
\textsf{Sans} and \texttt{Mono}.
\end{document}
"#,
        &LatexOptions::default(),
    );
    assert_eq!(
        fontspec.styles.default_character.family.name,
        "Liberation Serif"
    );
    let paragraph = paragraphs(&fontspec)[0];
    let sans = paragraph.runs.iter().find_map(|inline| match inline {
        Inline::Text(run) if run.text == "Sans" => Some(run.style.family.name.as_str()),
        _ => None,
    });
    let mono = paragraph.runs.iter().find_map(|inline| match inline {
        Inline::Text(run) if run.text == "Mono" => Some(run.style.family.name.as_str()),
        _ => None,
    });
    assert_eq!(sans, Some("Arial"));
    assert_eq!(mono, Some("Courier New"));

    let default_sans = read_latex(
        r#"\documentclass{article}
\usepackage{helvet}
\renewcommand{\familydefault}{\sfdefault}
\begin{document}x\end{document}
"#,
        &LatexOptions::default(),
    );
    assert_eq!(default_sans.styles.default_character.family.name, "Arial");

    let article = read_latex(
        r#"\documentclass[12pt]{article}
\begin{document}
\section{Title}
\subsection{Subtitle}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let sizes = paragraphs(&article)
        .iter()
        .filter_map(|paragraph| match paragraph.runs.first() {
            Some(Inline::Text(run)) => Some(run.style.size),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sizes[0], Twips::from_pt(17.28));
    assert_eq!(sizes[1], Twips::from_pt(14.4));

    let report = read_latex(
        r#"\documentclass[11pt]{report}
\begin{document}
\chapter{Chapter}
\section{Section}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let sizes = paragraphs(&report)
        .iter()
        .filter_map(|paragraph| match paragraph.runs.first() {
            Some(Inline::Text(run)) => Some(run.style.size),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sizes[0], Twips::from_pt(20.74));
    assert_eq!(sizes[1], Twips::from_pt(14.4));
}

#[test]
fn beamer_frames_become_page_breaks_and_titles() {
    let document = read_latex(
        r#"\documentclass{beamer}
\title{Deck}
\begin{document}
\begin{frame}
\titlepage
\end{frame}
\begin{frame}{First}
Alpha
\end{frame}
\section{Second}
\frame{
\frametitle{Inner title}
Beta
}
\end{document}"#,
        &LatexOptions::default(),
    );
    let blocks = &document.sections[0].blocks;
    let breaks = blocks
        .iter()
        .filter(|block| matches!(block, Block::PageBreak))
        .count();
    assert_eq!(breaks, 2);
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(all_text.iter().any(|value| value == "Deck"), "{all_text:?}");
    assert!(
        all_text.iter().any(|value| value == "First"),
        "{all_text:?}"
    );
    assert!(
        all_text.iter().any(|value| value == "Alpha"),
        "{all_text:?}"
    );
    assert!(
        all_text.iter().any(|value| value == "1 Second"),
        "{all_text:?}"
    );
    assert!(
        all_text.iter().any(|value| value == "Inner title"),
        "{all_text:?}"
    );
    assert!(all_text.iter().any(|value| value == "Beta"), "{all_text:?}");
}

#[test]
fn numbers_book_chapters_sections_and_subsections() {
    let document = read_latex(
        r#"\documentclass{book}
\begin{document}
\chapter{One}\label{chap:one}
\section{Two}
\subsection{Three}
Chapter is \ref{chap:one}.
\end{document}"#,
        &LatexOptions::default(),
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("1 One"), "{all_text}");
    assert!(all_text.contains("1.1 Two"), "{all_text}");
    assert!(all_text.contains("1.1.1 Three"), "{all_text}");
    assert!(all_text.contains("Chapter is 1."), "{all_text}");
    let levels = paragraphs(&document)
        .iter()
        .filter_map(|paragraph| paragraph.heading_level)
        .collect::<Vec<_>>();
    assert_eq!(levels, vec![1, 2, 3]);
}

#[test]
fn respects_secnumdepth_for_heading_numbers() {
    let article = read_latex(
        r#"\documentclass{article}
\setcounter{secnumdepth}{1}
\begin{document}
\section{One}\label{sec:one}
\subsection{Two}\label{sec:two}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert!(
        article.report.diagnostics.is_empty(),
        "{:?}",
        article.report.diagnostics
    );
    let texts = paragraphs(&article)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["1 One", "Two"]);

    let report = read_latex(
        r#"\documentclass{report}
\setcounter{secnumdepth}{0}
\begin{document}
\chapter{Chapter}
\section{Section}
\end{document}"#,
        &LatexOptions::default(),
    );
    assert!(
        report.report.diagnostics.is_empty(),
        "{:?}",
        report.report.diagnostics
    );
    let texts = paragraphs(&report)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["1 Chapter", "Section"]);
}

#[test]
fn parses_heading_titles_spanning_lines() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\subsection{Selected Honours and
Awards}\label{selected-honours-and-awards}
After.
\end{document}"#,
        &LatexOptions::default(),
    );
    assert!(
        document.report.diagnostics.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
    let texts = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["0.1 Selected Honours and Awards", "After."]);
}

#[test]
fn numbers_sections_equations_and_resolves_forward_references() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\section{Intro}\label{sec:intro}
See \ref{sec:intro} and \eqref{eq:one}.
\begin{equation}\label{eq:one}
x^2 + y^2 = 1
\end{equation}
\begin{align}\label{eq:align}
a &= b \\
c &= d
\end{align}
Back \ref{eq:one} and \ref{eq:align}.
\begin{figure}[h]
\caption{A figure}\label{fig:one}
\end{figure}
Figure is \ref{fig:one}.
\end{document}"#,
        &LatexOptions::default(),
    );
    let all_text = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("1 Intro"), "{all_text}");
    assert!(all_text.contains("See 1 and (1)."), "{all_text}");
    assert!(all_text.contains("Back 1 and 3."), "{all_text}");
    assert!(all_text.contains("Figure is 1."), "{all_text}");
    let math = paragraphs(&document)
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Math(math) => Some(math.source.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        math.iter().any(|source| source.contains("\\tag{1}")),
        "{math:?}"
    );
    assert!(
        math.iter()
            .any(|source| source.contains("\\tag{2}") && source.contains("\\tag{3}")),
        "{math:?}"
    );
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
fn parses_multicols_regions_with_local_gap_and_balanced_default() {
    let document = read_latex(
        r#"\documentclass{article}
\usepackage[columnsep=30pt]{geometry}
\begin{document}
Before.

\begin{multicols}{2}[ignored heading]
Alpha

\columnbreak
Beta
\end{multicols}

After.
\end{document}
"#,
        &LatexOptions::default(),
    );
    let blocks = &document.sections[0].blocks;
    let columns = blocks
        .iter()
        .find_map(|block| match block {
            Block::Columns(columns) => Some(columns),
            _ => None,
        })
        .expect("columns block");
    assert_eq!(columns.columns, 2);
    assert_eq!(columns.column_gap, Twips::from_pt(30.0));
    assert!(columns.balanced);
    assert_eq!(columns.blocks.len(), 2);
    let child_text = |block: &Block| match block {
        Block::Paragraph(paragraph) => Some(text(paragraph)),
        _ => None,
    };
    assert_eq!(child_text(&columns.blocks[0]).as_deref(), Some("Alpha"));
    assert_eq!(child_text(&columns.blocks[1]).as_deref(), Some("Beta"));
    let outer = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(outer.iter().any(|value| value == "Before."));
    assert!(outer.iter().any(|value| value == "After."));

    let starred = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{multicols*}{3}
Gamma
\end{multicols}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let columns = starred.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Columns(columns) => Some(columns),
            _ => None,
        })
        .expect("starred columns block");
    assert_eq!(columns.columns, 3);
    assert!(!columns.balanced);
}

#[test]
fn continues_enumerate_numbering_across_a_leading_multicols_group() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{enumerate}
\begin{multicols}{2}
\item One
\item Two
\end{multicols}
\setlength{\itemindent}{+.5in}
\item Three
\end{enumerate}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let blocks = &document.sections[0].blocks;
    let columns = blocks
        .iter()
        .find_map(|block| match block {
            Block::Columns(columns) => Some(columns),
            _ => None,
        })
        .expect("columns block");
    assert_eq!(columns.columns, 2);
    let items = columns
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(text(paragraph)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(items, vec!["1. One", "2. Two"]);
    let outer = paragraphs(&document)
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>();
    assert!(outer.iter().any(|value| value == "3. Three"), "{outer:?}");
    assert!(!outer.iter().any(|value| value.contains("+.5in")));
}

#[test]
fn splits_display_math_out_of_paragraphs() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
Before \[x^2\] after.

\[
y^2
\]
tail

$$z^2$$
\end{document}
"#,
        &LatexOptions::default(),
    );
    let blocks = &document.sections[0].blocks;
    assert!(matches!(&blocks[0], Block::Paragraph(p) if text(p) == "Before"));
    assert!(matches!(
        &blocks[1],
        Block::Paragraph(p) if p.runs.len() == 1
            && matches!(&p.runs[0], Inline::Math(math) if math.display && math.source == "x^2")
    ));
    assert!(matches!(&blocks[2], Block::Paragraph(p) if text(p) == "after."));
    assert!(matches!(
        &blocks[3],
        Block::Paragraph(p) if p.runs.len() == 1
            && matches!(&p.runs[0], Inline::Math(math) if math.display && math.source == "y^2")
    ));
    assert!(matches!(&blocks[4], Block::Paragraph(p) if text(p) == "tail"));
    assert!(matches!(
        &blocks[5],
        Block::Paragraph(p) if p.runs.len() == 1
            && matches!(&p.runs[0], Inline::Math(math) if math.display && math.source == "z^2")
    ));
}

#[test]
fn maps_eqnarray_to_aligned_display_math() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{eqnarray*}
a &=& b \\
c &<& d
\end{eqnarray*}
\begin{eqnarray}
e &=& f
\end{eqnarray}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let math = paragraphs(&document)
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Math(math) => Some(math),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(math.len(), 2);
    assert!(math[0].display);
    assert!(
        math[0].source.contains("\\begin{align*}"),
        "{:?}",
        math[0].source
    );
    assert!(math[0].source.contains("a &= b"), "{:?}", math[0].source);
    assert!(math[0].source.contains("c &< d"), "{:?}", math[0].source);
    assert!(!math[0].source.contains("&&"), "{:?}", math[0].source);
    assert!(math[1].source.contains("e &= f"), "{:?}", math[1].source);
    assert!(math[1].source.contains("\\tag{1}"), "{:?}", math[1].source);
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.message.contains("eqnarray"))
    );
}

#[test]
fn handles_display_math_inside_list_items() {
    let document = read_latex(
        r#"\documentclass{article}
\begin{document}
\begin{enumerate}
\item Before \[x^2\] after.
\item \begin{eqnarray*}
a &=& b \\
c &=& d
\end{eqnarray*} tail
\end{enumerate}
\end{document}
"#,
        &LatexOptions::default(),
    );
    let paragraphs = paragraphs(&document);
    let math = paragraphs
        .iter()
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Math(math) => Some(math),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(math.len(), 2);
    assert_eq!(math[0].source, "x^2");
    assert!(
        math[1].source.contains("\\begin{align*}"),
        "{:?}",
        math[1].source
    );
    assert!(math[1].source.contains("a &= b"), "{:?}", math[1].source);
    let all_text = paragraphs
        .iter()
        .map(|paragraph| text(paragraph))
        .collect::<Vec<_>>()
        .join("|");
    assert!(!all_text.contains("&&"), "{all_text}");
    for needle in ["Before", "after.", "tail"] {
        assert!(all_text.contains(needle), "{all_text}");
    }
    assert!(
        paragraphs
            .iter()
            .filter(|paragraph| paragraph
                .runs
                .iter()
                .any(|inline| matches!(inline, Inline::Math(math) if math.display)))
            .all(|paragraph| paragraph.runs.len() == 1)
    );
}

#[test]
fn math_run_can_be_constructed_directly() {
    let math = MathRun::new("x^2", ofdbox_folio_ir::TextStyle::default());
    assert!(!math.display);
    assert!(math.display().display);
}
