//! Restricted LaTeX document reader for OFDBox Folio.
//!
//! This is a document-level adapter, not a TeX engine. It handles a practical
//! subset of article-like LaTeX and maps it to Flow IR:
//!
//! - sections and headings (with preamble secnumdepth limits and multiline
//!   title arguments), paragraphs, emphasis, common text symbols and
//!   diacritics, inline box commands and inline/display math, including
//!   display-math environments that follow paragraph text;
//! - nested itemize/enumerate/description lists with optional labels and
//!   enumitem-style label/start/resume defaults, quotes, verbatim blocks and
//!   tables with column widths, rules, `\multicolumn`/`\multirow` (including
//!   natural-width overrides), `tabularx` and `longtable`;
//! - local raster and PDF `\includegraphics` with `width`/`height`/`scale`,
//!   `keepaspectratio`, `\graphicspath`, `angle`/`trim`/`viewport`, PDF page
//!   selection, `\caption` (numbered inside `figure`/`table`), subfigures and
//!   `\captionof`, `\footnote`, `\url` and `\href`;
//! - hyperref external link colors and PDF metadata from `\hypersetup` and
//!   hyperref package options;
//! - `calendar.sty`-style `calendar` environments as seven-column day tables
//!   with weekday/date headers and scriptsize activities;
//! - title/author/date and `\maketitle`, `\tableofcontents`, page breaks;
//! - standard document-class presets, common `geometry` options,
//!   standard-class paragraph indentation and skip with preamble
//!   `\parindent`/`\parskip` overrides and `\noindent`, text font
//!   packages/fontspec families, class-scaled heading sizes, per-heading
//!   `sectsty` and `titleformat` style codes, NFSS font-size/family switches and
//!   an approximate small-caps mode, standard color commands, table row/cell
//!   backgrounds and block box environments, side-by-side `minipage` rows,
//!   `wrapfigure`/`wraptable` approximations, even/odd fancy header/footer
//!   slots and first-page page-style overrides, and inline font-size/style
//!   declarations and beamer frames as pages;
//! - section/figure/table/equation numbering with local `\label`/`\ref`/
//!   `\eqref` resolution;
//! - recursive `\input`/`\include` files with cycle, depth and size limits;
//! - simple `\newcommand`/`\renewcommand` definitions with required arguments
//!   and an optional default, expanded before parsing with a bounded budget.
//!
//! Math is stored as a [`ofdbox_folio_ir::MathRun`] source fragment and laid out
//! later by the RaTeX-backed math subsystem. Unsupported commands and
//! environments are reported as Flow IR diagnostics instead of failing the
//! whole document.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use ofdbox_folio_ir::{
    Align, Block, Border, Cell, Column, ColumnWidth, ColumnsBlock, DateTime, Diagnostic,
    DiagnosticCode, Field, FieldKind, FloatingObject, FlowDocument, FontFamily, HeaderFooter,
    ImageAsset, ImageBlock, Inline, InlineImage, LineSpacing, Link, LinkTarget, Margins, MathRun,
    Metadata, Note, NoteKind, NoteRef, PageMark, ParaStyle, Paragraph, Point, PositionFrom, Rgba,
    Row, RowBlock, RowCell, Severity, Table, TableWidth, TextRun, TextStyle, TocBlock, Twips,
    VMerge, VerticalAlign, WrapMode, detect_image_format, image_dimensions,
};

/// Error returned when a LaTeX file cannot be read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LatexError {
    /// File system error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not valid UTF-8.
    #[error("invalid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
}

const LATIN_FALLBACK_FAMILIES: &[&str] =
    &["Times New Roman", "Arial", "DejaVu Sans", "DejaVu Serif"];

fn text_font_family(name: impl Into<String>) -> FontFamily {
    FontFamily {
        name: name.into(),
        fallback: LATIN_FALLBACK_FAMILIES
            .iter()
            .map(|family| (*family).to_owned())
            .collect(),
    }
}

/// LaTeX parsing options.
#[derive(Clone, Debug, PartialEq)]
pub struct LatexOptions {
    /// Body text style.
    pub body: TextStyle,
    /// Code and verbatim style.
    pub code: TextStyle,
    /// Page setup.
    pub page_setup: ofdbox_folio_ir::PageSetup,
    /// Base directory for relative `\includegraphics` paths.
    pub base_dir: Option<PathBuf>,
}

impl Default for LatexOptions {
    fn default() -> Self {
        let body = TextStyle {
            family: text_font_family("SimSun"),
            size: Twips::from_pt(11.0),
            ..TextStyle::default()
        };
        let code = TextStyle {
            family: text_font_family("Courier New"),
            size: Twips::from_pt(9.5),
            ..TextStyle::default()
        };
        Self {
            body,
            code,
            page_setup: ofdbox_folio_ir::PageSetup::a4(),
            base_dir: None,
        }
    }
}

impl LatexOptions {
    /// Use a base directory for relative image paths.
    pub fn with_base_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.base_dir = Some(dir.into());
        self
    }
}

/// Parse LaTeX from a string.
pub fn read_latex(text: &str, options: &LatexOptions) -> FlowDocument {
    let normalized = normalize_latex_text(text);
    let root_dir = options
        .base_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    let preprocessed = preprocess_latex_includes(&normalized, &root_dir);
    let (document, labels, unresolved) = Parser::new(options).parse(&preprocessed.text);
    let mut document = if unresolved && !labels.is_empty() {
        let (document, _, _) = Parser::with_labels(options, &labels).parse(&preprocessed.text);
        document
    } else {
        document
    };
    for (code, message) in preprocessed.warnings {
        document
            .report
            .diagnostics
            .push(Diagnostic::new(Severity::Warning, code, message));
    }
    document
}

/// Parse LaTeX from UTF-8 bytes.
pub fn read_latex_bytes(bytes: &[u8], options: &LatexOptions) -> Result<FlowDocument, LatexError> {
    let text = std::str::from_utf8(bytes)?;
    Ok(read_latex(text, options))
}

/// Read and parse a LaTeX file.
///
/// Relative image paths are resolved against the file's parent directory
/// unless [`LatexOptions::base_dir`] is already set.
pub fn read_latex_path(
    path: impl AsRef<Path>,
    mut options: LatexOptions,
) -> Result<FlowDocument, LatexError> {
    let path = path.as_ref();
    let bytes = fs::read(path)?;
    if options.base_dir.is_none() {
        options.base_dir = path.parent().map(Path::to_path_buf);
    }
    read_latex_bytes(&bytes, &options)
}

fn normalize_latex_text(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[derive(Clone, Debug)]
struct Macro {
    args: usize,
    default: Option<String>,
    body: String,
}

#[derive(Clone, Copy, Debug)]
enum CaptionKind {
    Figure,
    Table,
    SubFigure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClassProfile {
    Article,
    Report,
    Book,
    Letter,
    Beamer,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HeadingFamily {
    #[default]
    Body,
    Sans,
    Mono,
}

#[derive(Clone, Copy, Debug)]
enum FancySlot {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FancySlots {
    left: Option<String>,
    center: Option<String>,
    right: Option<String>,
}

impl FancySlots {
    fn set(&mut self, slot: FancySlot, content: String) {
        match slot {
            FancySlot::Left => self.left = Some(content),
            FancySlot::Center => self.center = Some(content),
            FancySlot::Right => self.right = Some(content),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FancyArea {
    Header,
    Footer,
    Both,
}

#[derive(Clone, Copy, Debug)]
struct FancyPlacement {
    header: bool,
    footer: bool,
    slot: FancySlot,
    even: bool,
    odd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageStyleKind {
    Plain,
    Empty,
    Fancy,
}

#[derive(Clone, Debug)]
struct BoxStyle {
    background: Option<Rgba>,
    frame: Option<Rgba>,
    title_background: Option<Rgba>,
    title_color: Option<Rgba>,
    border_width: Twips,
    padding: Margins,
    title: Option<String>,
    font_title: Option<String>,
}

/// One day cell parsed from a `calendar` environment.
struct CalendarDay {
    header: String,
    events: String,
    blank: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListKind {
    Itemize,
    Enumerate,
    Description,
}

impl ListKind {
    fn index(self) -> usize {
        match self {
            Self::Itemize => 0,
            Self::Enumerate => 1,
            Self::Description => 2,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ListSpec {
    label: Option<String>,
    legacy_label: Option<String>,
    start: Option<u32>,
    resume: bool,
}

struct ListItem {
    label: Option<String>,
    content: String,
}

enum ListSegment {
    Text(String),
    Environment {
        environment: String,
        content: String,
    },
}

fn list_kind(name: &str) -> Option<ListKind> {
    match name.trim() {
        "itemize" => Some(ListKind::Itemize),
        "enumerate" => Some(ListKind::Enumerate),
        "description" => Some(ListKind::Description),
        _ => None,
    }
}

struct ParsedHeading {
    level: u8,
    title: String,
    starred: bool,
    labels: Vec<String>,
}

#[derive(Default)]
struct CaptureFrame {
    blocks: Vec<Block>,
    pending_row: Vec<RowCell>,
    minipage_row_open: bool,
}

struct Parser {
    options: LatexOptions,
    document: FlowDocument,
    captures: Vec<CaptureFrame>,
    pending_row: Vec<RowCell>,
    minipage_row_open: bool,
    pending_wrap_floats: Vec<FloatingObject>,
    macros: HashMap<String, Macro>,
    graphics_paths: Vec<PathBuf>,
    lines: Vec<String>,
    index: usize,
    list_depth: usize,
    list_counters: [u32; 6],
    list_specs: [ListSpec; 3],
    sans_family: Option<String>,
    sans_default: bool,
    footnote_depth: usize,
    next_note: u32,
    title: Option<String>,
    author: Option<String>,
    date: Option<String>,
    caption_kind: Option<CaptionKind>,
    page_number_footer: bool,
    figure_count: u32,
    table_count: u32,
    subfigure_count: u32,
    line_width_override: Option<Twips>,
    alignment_override: Option<Align>,
    paragraph_indent: Twips,
    paragraph_skip: Twips,
    suppress_next_indent: bool,
    heading_alignment: Option<Align>,
    heading_family: HeadingFamily,
    heading_bold: bool,
    heading_italic: bool,
    heading_formats: [Vec<String>; 6],
    fancy_enabled: bool,
    fancy_page_style: bool,
    fancy_header_odd: FancySlots,
    fancy_header_even: FancySlots,
    fancy_footer_odd: FancySlots,
    fancy_footer_even: FancySlots,
    fancy_head_rule: Twips,
    fancy_foot_rule: Twips,
    fancy_defined_styles: Vec<String>,
    first_page_style: Option<PageStyleKind>,
    body_content_started: bool,
    emitting_title: bool,
    colors: HashMap<String, Rgba>,
    hyper_colorlinks: bool,
    hyper_hidelinks: bool,
    hyper_url_color: Option<String>,
    paper_size: (Twips, Twips),
    landscape: bool,
    is_beamer: bool,
    frame_count: u32,
    pending_beamer_headings: Vec<(u8, String, Option<String>)>,
    labels: HashMap<String, String>,
    unresolved_references: bool,
    last_label_target: Option<String>,
    section_counters: [u32; 6],
    secnumdepth: Option<i32>,
    equation_count: u32,
    uses_chapters: bool,
    calendar_start_day: u8,
}

impl Parser {
    fn new(options: &LatexOptions) -> Self {
        Self::with_labels(options, &HashMap::new())
    }

    fn with_labels(options: &LatexOptions, labels: &HashMap<String, String>) -> Self {
        let options = options.clone();
        let mut document = FlowDocument::new(Metadata::default());
        document.sections[0].setup = options.page_setup;
        document.styles.default_character = options.body.clone();
        let landscape = options.page_setup.width.0 > options.page_setup.height.0;
        let paper_size = if landscape {
            (options.page_setup.height, options.page_setup.width)
        } else {
            (options.page_setup.width, options.page_setup.height)
        };
        Self {
            options,
            document,
            captures: Vec::new(),
            pending_row: Vec::new(),
            minipage_row_open: false,
            pending_wrap_floats: Vec::new(),
            macros: HashMap::new(),
            graphics_paths: Vec::new(),
            lines: Vec::new(),
            index: 0,
            list_depth: 0,
            list_counters: [0; 6],
            list_specs: [
                ListSpec::default(),
                ListSpec::default(),
                ListSpec::default(),
            ],
            sans_family: None,
            sans_default: false,
            footnote_depth: 0,
            next_note: 1,
            title: None,
            author: None,
            date: None,
            caption_kind: None,
            page_number_footer: false,
            figure_count: 0,
            table_count: 0,
            subfigure_count: 0,
            line_width_override: None,
            alignment_override: None,
            paragraph_indent: Twips::ZERO,
            paragraph_skip: Twips::from_pt(6.0),
            suppress_next_indent: true,
            heading_alignment: None,
            heading_family: HeadingFamily::Body,
            heading_bold: true,
            heading_italic: false,
            heading_formats: std::array::from_fn(|_| Vec::new()),
            fancy_enabled: false,
            fancy_page_style: false,
            fancy_header_odd: FancySlots::default(),
            fancy_header_even: FancySlots::default(),
            fancy_footer_odd: FancySlots::default(),
            fancy_footer_even: FancySlots::default(),
            fancy_head_rule: Twips::from_pt(0.4),
            fancy_foot_rule: Twips::ZERO,
            fancy_defined_styles: Vec::new(),
            first_page_style: None,
            body_content_started: false,
            emitting_title: false,
            colors: HashMap::new(),
            hyper_colorlinks: false,
            hyper_hidelinks: false,
            hyper_url_color: None,
            paper_size,
            landscape,
            is_beamer: false,
            frame_count: 0,
            pending_beamer_headings: Vec::new(),
            labels: labels.clone(),
            unresolved_references: false,
            last_label_target: None,
            section_counters: [0; 6],
            secnumdepth: None,
            equation_count: 0,
            uses_chapters: false,
            calendar_start_day: 1,
        }
    }

    fn parse(mut self, text: &str) -> (FlowDocument, HashMap<String, String>, bool) {
        let uncommented = strip_comments(text);
        let (preamble, body) = split_document(&uncommented);
        self.parse_preamble(preamble);
        let (expanded, truncated) = expand_macros(body, &self.macros);
        if truncated {
            self.warn(
                DiagnosticCode::LimitExceeded,
                "macro expansion exceeded its output budget; remaining input may be truncated",
            );
        }
        self.lines = expanded.lines().map(str::to_owned).collect();
        self.index = 0;
        self.parse_block_lines();
        self.flush_pending_row();
        self.flush_pending_wrap_floats();
        self.apply_page_style_settings();
        debug_assert!(self.captures.is_empty());
        (self.document, self.labels, self.unresolved_references)
    }

    fn push_block(&mut self, block: Block) {
        let is_paragraph = matches!(&block, Block::Paragraph(_));
        self.flush_pending_row();
        self.push_block_raw(block);
        if is_paragraph && self.captures.is_empty() {
            self.flush_pending_wrap_floats();
        }
    }

    fn flush_pending_wrap_floats(&mut self) {
        if self.pending_wrap_floats.is_empty() || !self.captures.is_empty() {
            return;
        }
        let floats = std::mem::take(&mut self.pending_wrap_floats);
        for floating in floats {
            self.push_block(Block::Floating(Box::new(floating)));
        }
    }

    fn push_block_raw(&mut self, block: Block) {
        if !self.emitting_title {
            self.body_content_started = true;
        }
        if let Some(frame) = self.captures.last_mut() {
            frame.blocks.push(block);
        } else {
            self.document.push(block);
        }
        self.suppress_next_indent = true;
    }

    fn push_row_cell(&mut self, cell: RowCell, available_width: Twips) {
        let gap = self.row_gap();
        let (count, existing_width) = if let Some(frame) = self.captures.last() {
            (
                frame.pending_row.len(),
                frame
                    .pending_row
                    .iter()
                    .fold(Twips::ZERO, |total, cell| total + cell.width),
            )
        } else {
            (
                self.pending_row.len(),
                self.pending_row
                    .iter()
                    .fold(Twips::ZERO, |total, cell| total + cell.width),
            )
        };
        if count > 0 && existing_width + gap * count as i64 + cell.width > available_width {
            self.flush_pending_row();
        }
        if let Some(frame) = self.captures.last_mut() {
            frame.pending_row.push(cell);
        } else {
            self.pending_row.push(cell);
        }
    }

    fn row_gap(&self) -> Twips {
        Twips::from_pt(self.options.body.size.to_pt() * 0.3)
    }

    fn minipage_row_is_open(&self) -> bool {
        self.captures
            .last()
            .map_or(self.minipage_row_open, |frame| frame.minipage_row_open)
    }

    fn set_minipage_row_open(&mut self, open: bool) {
        if let Some(frame) = self.captures.last_mut() {
            frame.minipage_row_open = open;
        } else {
            self.minipage_row_open = open;
        }
    }

    fn take_pending_row_cells(&mut self) -> Vec<RowCell> {
        if let Some(frame) = self.captures.last_mut() {
            frame.minipage_row_open = false;
            std::mem::take(&mut frame.pending_row)
        } else {
            self.minipage_row_open = false;
            std::mem::take(&mut self.pending_row)
        }
    }

    fn flush_pending_row(&mut self) {
        let cells = self.take_pending_row_cells();
        if cells.is_empty() {
            return;
        }
        let gap = self.row_gap();
        let row = RowBlock {
            cells,
            gap,
            alignment: Align::Center,
        };
        self.push_block_raw(Block::Row(row));
    }

    fn begin_capture(&mut self) {
        self.captures.push(CaptureFrame::default());
    }

    fn end_capture(&mut self) -> Vec<Block> {
        self.flush_pending_row();
        self.captures
            .pop()
            .map(|frame| frame.blocks)
            .unwrap_or_default()
    }

    fn parse_preamble(&mut self, preamble: &str) {
        let chars: Vec<char> = preamble.chars().collect();
        let mut position = 0usize;
        while position < chars.len() {
            if chars[position] != '\\' {
                position += 1;
                continue;
            }
            let start = position;
            position += 1;
            let name = parse_command_name(&chars, &mut position);
            if name.is_empty() {
                continue;
            }
            match name.as_str() {
                "newcommand" | "renewcommand" => {
                    if chars.get(position) == Some(&'*') {
                        position += 1;
                    }
                    let Some((definition_name, macro_definition)) =
                        parse_macro_definition(&chars, &mut position)
                    else {
                        continue;
                    };
                    if definition_name == "familydefault" {
                        let body = macro_definition.body.trim();
                        if body == "\\sfdefault" {
                            self.sans_default = true;
                        } else if body == "\\rmdefault" {
                            self.sans_default = false;
                        }
                    }
                    if definition_name == "headrulewidth" || definition_name == "footrulewidth" {
                        self.apply_fancy_rule(&definition_name, &macro_definition.body);
                    }
                    self.macros.insert(definition_name, macro_definition);
                }
                "title" => {
                    if let Some(value) = take_argument(&chars, &mut position) {
                        let expanded = expand_macros(&value, &self.macros).0;
                        self.title = Some(expanded.trim().to_owned());
                    }
                }
                "author" => {
                    if let Some(value) = take_argument(&chars, &mut position) {
                        let expanded = expand_macros(&value, &self.macros).0;
                        self.author = Some(expanded.trim().to_owned());
                    }
                }
                "date" => {
                    if let Some(value) = take_argument(&chars, &mut position) {
                        let expanded = expand_macros(&value, &self.macros).0;
                        self.date = Some(expanded.trim().to_owned());
                    }
                }
                "setcounter" => {
                    let counter = take_argument(&chars, &mut position);
                    let value = take_argument(&chars, &mut position);
                    if let (Some(counter), Some(value)) = (counter, value)
                        && counter.trim() == "secnumdepth"
                        && let Ok(depth) = value.trim().parse::<i32>()
                    {
                        self.secnumdepth = Some(depth);
                    }
                }
                "hypersetup" => {
                    if let Some(options) = take_argument(&chars, &mut position) {
                        self.apply_hypersetup(&options);
                    }
                }
                "graphicspath" => {
                    if let Some(value) = take_argument(&chars, &mut position) {
                        self.graphics_paths
                            .extend(parse_graphics_paths(&value).into_iter().map(PathBuf::from));
                    }
                }
                "documentclass" => {
                    let options = if chars.get(position) == Some(&'[') {
                        take_optional(&chars, &mut position)
                    } else {
                        None
                    };
                    if let Some(class) = take_argument(&chars, &mut position) {
                        self.apply_document_class(&class, options.as_deref());
                    }
                }
                "pagestyle" => {
                    if let Some(style) = take_argument(&chars, &mut position) {
                        self.set_page_style(&style);
                    }
                }
                "thispagestyle" => {
                    if let Some(style) = take_argument(&chars, &mut position) {
                        self.record_first_page_style(&style);
                    }
                }
                "usepackage" | "RequirePackage" => {
                    let options = if chars.get(position) == Some(&'[') {
                        take_optional(&chars, &mut position)
                    } else {
                        None
                    };
                    if let Some(packages) = take_argument(&chars, &mut position) {
                        for package in packages.split(',').map(str::trim) {
                            if package.eq_ignore_ascii_case("geometry") {
                                self.apply_geometry(options.as_deref());
                            } else if package.eq_ignore_ascii_case("fullpage") {
                                self.apply_fullpage(options.as_deref());
                            } else if package.eq_ignore_ascii_case("titlesec") {
                                self.apply_titlesec(options.as_deref());
                            } else if package.eq_ignore_ascii_case("fancyhdr") {
                                self.fancy_enabled = true;
                            } else if package.eq_ignore_ascii_case("hyperref")
                                && let Some(options) = options.as_deref()
                            {
                                self.apply_hypersetup(options);
                            }
                            self.apply_font_package(package);
                        }
                    }
                }
                "geometry" => {
                    if let Some(options) = take_argument(&chars, &mut position) {
                        self.apply_geometry(Some(&options));
                    }
                }
                "setlength" | "addtolength" => {
                    let target = take_argument(&chars, &mut position);
                    let value = take_argument(&chars, &mut position);
                    if let (Some(target), Some(value)) = (target, value) {
                        self.apply_length_setting(&target, &value, name == "addtolength");
                    }
                }
                "chapterfont" | "sectionfont" | "subsectionfont" | "subsubsectionfont"
                | "paragraphfont" | "subparagraphfont" => {
                    let index = name.strip_suffix("font").and_then(heading_command_index);
                    if let (Some(index), Some(code)) = (index, take_argument(&chars, &mut position))
                    {
                        self.heading_formats[index].push(code);
                    }
                }
                "titleformat" => {
                    let starred = chars.get(position) == Some(&'*');
                    if starred {
                        position += 1;
                    }
                    let command = take_argument(&chars, &mut position);
                    let (format, before) = if starred {
                        (take_argument(&chars, &mut position), None)
                    } else {
                        let _shape = take_optional(&chars, &mut position);
                        let format = take_argument(&chars, &mut position);
                        let _label = take_argument(&chars, &mut position);
                        let _separator = take_argument(&chars, &mut position);
                        let before = take_argument(&chars, &mut position);
                        let _after = take_optional(&chars, &mut position);
                        (format, before)
                    };
                    if let (Some(command), Some(format)) = (command, format)
                        && let Some(index) =
                            heading_command_index(command.trim().trim_start_matches('\\'))
                    {
                        self.heading_formats[index].push(format);
                        if let Some(before) = before
                            && !before.trim().is_empty()
                        {
                            self.heading_formats[index].push(before);
                        }
                    }
                }
                "titlespacing" => {
                    if chars.get(position) == Some(&'*') {
                        position += 1;
                    }
                    for _ in 0..4 {
                        let _ = take_argument(&chars, &mut position);
                    }
                    let _ = take_optional(&chars, &mut position);
                }
                "fancyhead" | "fancyfoot" => {
                    skip_whitespace(&chars, &mut position);
                    let positions = if chars.get(position) == Some(&'[') {
                        take_optional(&chars, &mut position)
                    } else {
                        None
                    };
                    let content = take_argument(&chars, &mut position);
                    let area = if name == "fancyhead" {
                        FancyArea::Header
                    } else {
                        FancyArea::Footer
                    };
                    self.apply_fancy_command(area, positions.as_deref(), content);
                }
                "fancyhf" => {
                    skip_whitespace(&chars, &mut position);
                    let positions = if chars.get(position) == Some(&'[') {
                        take_optional(&chars, &mut position)
                    } else {
                        None
                    };
                    let content = take_argument(&chars, &mut position);
                    self.apply_fancy_command(FancyArea::Both, positions.as_deref(), content);
                }
                "lhead" | "chead" | "rhead" | "lfoot" | "cfoot" | "rfoot" => {
                    skip_whitespace(&chars, &mut position);
                    if chars.get(position) == Some(&'[') {
                        let _ = take_optional(&chars, &mut position);
                    }
                    if let Some(content) = take_argument(&chars, &mut position) {
                        let (header, slot) = match name.as_str() {
                            "lhead" => (true, FancySlot::Left),
                            "chead" => (true, FancySlot::Center),
                            "rhead" => (true, FancySlot::Right),
                            "lfoot" => (false, FancySlot::Left),
                            "cfoot" => (false, FancySlot::Center),
                            _ => (false, FancySlot::Right),
                        };
                        if header {
                            self.fancy_header_odd.set(slot, content.clone());
                            self.fancy_header_even.set(slot, content);
                        } else {
                            self.fancy_footer_odd.set(slot, content.clone());
                            self.fancy_footer_even.set(slot, content);
                        }
                    }
                }
                "fancypagestyle" => {
                    skip_whitespace(&chars, &mut position);
                    if let Some(style) = take_argument(&chars, &mut position) {
                        let style = style.trim().to_ascii_lowercase();
                        if !style.is_empty() && !self.fancy_defined_styles.contains(&style) {
                            self.fancy_defined_styles.push(style);
                        }
                        self.fancy_enabled = true;
                    }
                }
                "definecolor" => {
                    let color_name = take_argument(&chars, &mut position);
                    let model = take_argument(&chars, &mut position);
                    let specification = take_argument(&chars, &mut position);
                    match (color_name, model, specification) {
                        (Some(color_name), Some(model), Some(specification)) => {
                            let color_name = color_name.trim();
                            match parse_color_model(&model, &specification) {
                                Some(color) if !color_name.is_empty() => {
                                    self.colors.insert(color_name.to_owned(), color);
                                }
                                Some(_) => self.warn(
                                    DiagnosticCode::Unsupported,
                                    "LaTeX color definition has an empty color name",
                                ),
                                None => self.warn(
                                    DiagnosticCode::Unsupported,
                                    format!(
                                        "unsupported LaTeX color model or value: {model} {{{specification}}}"
                                    ),
                                ),
                            }
                        }
                        _ => self.warn(
                            DiagnosticCode::Unsupported,
                            "malformed LaTeX color definition",
                        ),
                    }
                }
                "setmainfont" | "setromanfont" | "setCJKmainfont" => {
                    if let Some(font) = take_font_spec(&chars, &mut position) {
                        self.options.body.family = text_font_family(font);
                        self.sync_page_setup();
                    }
                }
                "setsansfont" | "setCJKsansfont" => {
                    if let Some(font) = take_font_spec(&chars, &mut position) {
                        self.sans_family = Some(font);
                    }
                }
                "setmonofont" | "setCJKmonofont" => {
                    if let Some(font) = take_font_spec(&chars, &mut position) {
                        self.options.code.family = text_font_family(font);
                    }
                }
                "setlist" => {
                    if chars.get(position) == Some(&'*') {
                        position += 1;
                    }
                    let environments = if chars.get(position) == Some(&'[') {
                        take_optional(&chars, &mut position).map(|value| {
                            split_list_option_parts(&value)
                                .into_iter()
                                .filter_map(|name| list_kind(&name))
                                .collect::<Vec<_>>()
                        })
                    } else {
                        None
                    };
                    if let Some(options) = take_argument(&chars, &mut position) {
                        let kinds = environments.unwrap_or_else(|| {
                            vec![
                                ListKind::Itemize,
                                ListKind::Enumerate,
                                ListKind::Description,
                            ]
                        });
                        for kind in kinds {
                            let spec = parse_list_spec(&options, kind);
                            merge_list_spec(&mut self.list_specs[kind.index()], &spec);
                        }
                    }
                }
                _ => {
                    // Skip the command name; arguments are left for the loop so
                    // that definitions nested in a preamble command still work.
                    let _ = start;
                }
            }
        }
        if self.sans_default {
            let family = self
                .sans_family
                .clone()
                .unwrap_or_else(|| "Arial".to_owned());
            self.options.body.family = text_font_family(family);
            self.sync_page_setup();
        }
    }

    fn apply_page_style_settings(&mut self) {
        if self.fancy_page_style {
            self.apply_fancy_page_style();
        } else if self.page_number_footer {
            self.apply_default_page_footer();
        }
        self.apply_first_page_style();
    }

    fn plain_page_footer() -> HeaderFooter {
        let mut paragraph = Paragraph::new(ParaStyle {
            align: Align::Center,
            ..ParaStyle::default()
        });
        paragraph
            .runs
            .push(Inline::Field(Field::new(FieldKind::PageNumber)));
        HeaderFooter {
            blocks: vec![Block::Paragraph(paragraph)],
        }
    }

    fn apply_default_page_footer(&mut self) {
        self.document.sections[0].footers.default = Some(Self::plain_page_footer());
    }

    fn page_style_kind(&mut self, style: &str) -> Option<PageStyleKind> {
        let style = style.trim().to_ascii_lowercase();
        match style.as_str() {
            "plain" => Some(PageStyleKind::Plain),
            "empty" => Some(PageStyleKind::Empty),
            "fancy" | "fancyplain" => Some(PageStyleKind::Fancy),
            other
                if self.fancy_enabled
                    && self
                        .fancy_defined_styles
                        .iter()
                        .any(|defined| defined == other) =>
            {
                Some(PageStyleKind::Fancy)
            }
            other => {
                self.warn(
                    DiagnosticCode::Unsupported,
                    format!("unsupported LaTeX page style: {other}"),
                );
                None
            }
        }
    }

    fn set_page_style(&mut self, style: &str) {
        match self.page_style_kind(style) {
            Some(PageStyleKind::Plain) => {
                self.page_number_footer = true;
                self.fancy_page_style = false;
            }
            Some(PageStyleKind::Empty) => {
                self.page_number_footer = false;
                self.fancy_page_style = false;
            }
            Some(PageStyleKind::Fancy) => {
                self.page_number_footer = false;
                self.fancy_page_style = true;
            }
            None => {
                self.page_number_footer = false;
                self.fancy_page_style = false;
            }
        }
    }

    fn apply_font_package(&mut self, package: &str) {
        let package = package.trim().to_ascii_lowercase();
        if let Some(family) = match package.as_str() {
            "times" | "mathptmx" | "newtxtext" | "txfonts" => Some("Times New Roman"),
            "mathpazo" | "newpxtext" | "pxfonts" | "kpfonts" | "palatino" => {
                Some("Palatino Linotype")
            }
            "lmodern" => Some("Latin Modern Roman"),
            "fourier" | "fouriernc" | "utopia" => Some("Utopia"),
            "libertine" | "libertinus" => Some("Linux Libertine"),
            "ebgaramond" => Some("EB Garamond"),
            "charter" => Some("Charter"),
            "bookman" => Some("Bookman Old Style"),
            "roboto" => Some("Roboto"),
            "opensans" => Some("Open Sans"),
            _ => None,
        } {
            self.options.body.family = text_font_family(family);
            self.sync_page_setup();
        }
        match package.as_str() {
            "helvet" => self.sans_family = Some("Arial".to_owned()),
            "courier" => self.options.code.family = text_font_family("Courier New"),
            "inconsolata" => self.options.code.family = text_font_family("Inconsolata"),
            "sourcecodepro" => self.options.code.family = text_font_family("Source Code Pro"),
            _ => {}
        }
    }

    fn apply_fullpage(&mut self, options: Option<&str>) {
        let values = option_values(options);
        let margin = if values.iter().any(|value| value == "cm") {
            Twips::from_mm(15.0)
        } else {
            Twips::from_pt(72.0)
        };
        self.options.page_setup.margins = Margins::uniform(margin);
        let page_style = values
            .iter()
            .find(|value| {
                matches!(
                    value.as_str(),
                    "plain" | "empty" | "headings" | "myheadings"
                )
            })
            .map(String::as_str)
            .unwrap_or("plain");
        self.set_page_style(page_style);
        self.sync_page_setup();
    }

    fn apply_length_setting(&mut self, target: &str, value: &str, add: bool) {
        let target = target.trim();
        if target != "\\parindent" && target != "\\parskip" {
            return;
        }
        let style = self.options.body.clone();
        let context = self.image_context(&style);
        let expanded = expand_macros(value, &self.macros).0;
        // Only the base dimension of values such as `6pt plus 2pt` is modeled.
        let Some(length) = parse_length_prefix(expanded.trim(), &context) else {
            return;
        };
        if target == "\\parindent" {
            self.paragraph_indent = if add {
                Twips(self.paragraph_indent.0 + length.0)
            } else {
                length
            };
        } else {
            self.paragraph_skip = if add {
                Twips(self.paragraph_skip.0 + length.0)
            } else {
                length
            };
        }
    }

    fn apply_titlesec(&mut self, options: Option<&str>) {
        for option in option_values(options) {
            match option.as_str() {
                "rm" => self.heading_family = HeadingFamily::Body,
                "sf" => self.heading_family = HeadingFamily::Sans,
                "tt" => self.heading_family = HeadingFamily::Mono,
                "md" => self.heading_bold = false,
                "bf" => self.heading_bold = true,
                "up" => self.heading_italic = false,
                "it" | "sl" => self.heading_italic = true,
                "center" => self.heading_alignment = Some(Align::Center),
                "raggedright" => self.heading_alignment = Some(Align::Left),
                "raggedleft" => self.heading_alignment = Some(Align::Right),
                _ => {}
            }
        }
    }

    fn record_first_page_style(&mut self, style: &str) {
        if let Some(kind) = self.page_style_kind(style) {
            self.first_page_style = Some(kind);
        }
    }

    fn apply_fancy_command(
        &mut self,
        area: FancyArea,
        positions: Option<&str>,
        content: Option<String>,
    ) {
        let Some(content) = content else {
            return;
        };
        for placement in fancy_placements(positions, area) {
            if placement.header {
                if placement.odd {
                    self.fancy_header_odd.set(placement.slot, content.clone());
                }
                if placement.even {
                    self.fancy_header_even.set(placement.slot, content.clone());
                }
            }
            if placement.footer {
                if placement.odd {
                    self.fancy_footer_odd.set(placement.slot, content.clone());
                }
                if placement.even {
                    self.fancy_footer_even.set(placement.slot, content.clone());
                }
            }
        }
    }

    fn apply_fancy_rule(&mut self, name: &str, value: &str) {
        if name != "headrulewidth" && name != "footrulewidth" {
            return;
        }
        let style = self.options.body.clone();
        let context = self.image_context(&style);
        let expanded = expand_macros(value, &self.macros).0;
        let Some(length) = parse_length_prefix(expanded.trim(), &context) else {
            return;
        };
        if name == "headrulewidth" {
            self.fancy_head_rule = length;
        } else {
            self.fancy_foot_rule = length;
        }
    }

    fn build_fancy_area(
        &mut self,
        slots: &FancySlots,
        rule: Twips,
        header: bool,
    ) -> Option<HeaderFooter> {
        let left = slots.left.as_deref();
        let center = slots.center.as_deref();
        let right = slots.right.as_deref();
        let any_content = [left, center, right]
            .into_iter()
            .flatten()
            .any(|content| !content.trim().is_empty());
        if !any_content && rule.0 <= 0 {
            return None;
        }
        let mut cells = Vec::with_capacity(3);
        let slot_weight = |content: Option<&str>| -> u16 {
            content
                .map(|content| {
                    content
                        .chars()
                        .map(|character| if character.is_ascii() { 1 } else { 2 })
                        .sum::<usize>()
                        .max(1)
                })
                .unwrap_or(1)
                .min(u16::MAX as usize) as u16
        };
        // Left and right share the same weight so the center field stays
        // centered on the page. Sizing the center from its content avoids
        // wrapping a long centered header into two lines, which would in turn
        // make the header overflow its area.
        let side_weight = slot_weight(left).max(slot_weight(right));
        let center_weight = slot_weight(center);
        for (content, align) in [
            (left, Align::Left),
            (center, Align::Center),
            (right, Align::Right),
        ] {
            let paragraph = self.fancy_cell_paragraph(content, align);
            let mut cell = Cell::new(vec![Block::Paragraph(paragraph)]);
            cell.padding = Some(Margins::uniform(Twips::ZERO));
            if rule.0 > 0 {
                let border = Border {
                    width: rule,
                    ..Border::default()
                };
                if header {
                    cell.borders.bottom = Some(border);
                } else {
                    cell.borders.top = Some(border);
                }
            }
            cells.push(cell);
        }
        let mut table = Table::new(vec![
            Column {
                width: ColumnWidth::Weight(side_weight),
            },
            Column {
                width: ColumnWidth::Weight(center_weight),
            },
            Column {
                width: ColumnWidth::Weight(side_weight),
            },
        ]);
        table.rows.push(Row::new(cells));
        table.cell_padding = Margins::uniform(Twips::ZERO);
        table.width = TableWidth::Percent(100.0);
        table.autofit = false;
        Some(HeaderFooter {
            blocks: vec![Block::Table(table)],
        })
    }

    fn fancy_cell_paragraph(&mut self, content: Option<&str>, align: Align) -> Paragraph {
        let mut style = self.paragraph_style();
        style.align = align;
        style.space_before = Twips::ZERO;
        style.space_after = Twips::ZERO;
        style.first_line_indent = Twips::ZERO;
        let mut paragraph = Paragraph::new(style);
        if let Some(content) = content.filter(|content| !content.trim().is_empty()) {
            let body = self.options.body.clone();
            let (expanded, truncated) = expand_macros(content, &self.macros);
            if truncated {
                self.warn(
                    DiagnosticCode::LimitExceeded,
                    "macro expansion in header or footer exceeded its output budget",
                );
            }
            paragraph.runs = self.parse_inlines(&expanded, &body);
        }
        paragraph
    }

    fn apply_fancy_page_style(&mut self) {
        let header_odd_slots = self.fancy_header_odd.clone();
        let header_even_slots = self.fancy_header_even.clone();
        let footer_odd_slots = self.fancy_footer_odd.clone();
        let footer_even_slots = self.fancy_footer_even.clone();
        let head_rule = self.fancy_head_rule;
        let foot_rule = self.fancy_foot_rule;
        let header_odd = self.build_fancy_area(&header_odd_slots, head_rule, true);
        let footer_odd = self.build_fancy_area(&footer_odd_slots, foot_rule, false);
        let header_even = if header_odd_slots != header_even_slots {
            Some(
                self.build_fancy_area(&header_even_slots, head_rule, true)
                    .unwrap_or_else(empty_header_footer),
            )
        } else {
            None
        };
        let footer_even = if footer_odd_slots != footer_even_slots {
            Some(
                self.build_fancy_area(&footer_even_slots, foot_rule, false)
                    .unwrap_or_else(empty_header_footer),
            )
        } else {
            None
        };
        let even = header_even.is_some() || footer_even.is_some();
        self.document.sections[0].headers.default = header_odd;
        self.document.sections[0].headers.even = header_even;
        self.document.sections[0].footers.default = footer_odd;
        self.document.sections[0].footers.even = footer_even;
        self.options.page_setup.even_and_odd_headers = even;
        self.sync_page_setup();
    }

    fn apply_first_page_style(&mut self) {
        let Some(style) = self.first_page_style else {
            return;
        };
        match style {
            PageStyleKind::Empty => {
                self.document.sections[0].headers.first = Some(empty_header_footer());
                self.document.sections[0].footers.first = Some(empty_header_footer());
            }
            PageStyleKind::Plain => {
                self.document.sections[0].headers.first = Some(empty_header_footer());
                self.document.sections[0].footers.first = Some(Self::plain_page_footer());
            }
            PageStyleKind::Fancy => {
                let header_slots = self.fancy_header_odd.clone();
                let footer_slots = self.fancy_footer_odd.clone();
                let head_rule = self.fancy_head_rule;
                let foot_rule = self.fancy_foot_rule;
                let header = self
                    .build_fancy_area(&header_slots, head_rule, true)
                    .unwrap_or_else(empty_header_footer);
                let footer = self
                    .build_fancy_area(&footer_slots, foot_rule, false)
                    .unwrap_or_else(empty_header_footer);
                self.document.sections[0].headers.first = Some(header);
                self.document.sections[0].footers.first = Some(footer);
            }
        }
    }

    fn apply_document_class(&mut self, class: &str, options: Option<&str>) {
        let class_name = class.trim().to_ascii_lowercase();
        let profile = document_class_profile(&class_name);
        let values = option_values(options);
        let font_size = values.iter().find_map(|value| match value.as_str() {
            "10pt" => Some(10.0),
            "11pt" => Some(11.0),
            "12pt" => Some(12.0),
            _ => None,
        });
        let paper = values
            .iter()
            .find_map(|value| paper_dimensions(value).map(|size| (value, size)));
        let landscape = if values.iter().any(|value| value == "landscape") {
            Some(true)
        } else if values.iter().any(|value| value == "portrait") {
            Some(false)
        } else {
            None
        };
        let columns =
            profile != ClassProfile::Beamer && values.iter().any(|value| value == "twocolumn");

        if profile == ClassProfile::Unknown {
            if let Some((_, size)) = paper {
                self.paper_size = size;
            }
            if let Some(landscape) = landscape {
                self.landscape = landscape;
            }
            if let Some(size) = font_size {
                self.options.body.size = Twips::from_pt(size);
            }
            self.is_beamer = false;
            self.uses_chapters = false;
            self.page_number_footer = false;
            self.options.page_setup.columns = if columns { 2 } else { 1 };
            self.options.page_setup.column_gap = Twips::from_pt(10.0);
            self.apply_page_dimensions();
            self.sync_page_setup();
            self.warn(
                DiagnosticCode::Unsupported,
                format!("unsupported LaTeX document class: {}", class.trim()),
            );
            return;
        }

        self.is_beamer = profile == ClassProfile::Beamer;
        self.uses_chapters = matches!(profile, ClassProfile::Report | ClassProfile::Book);
        self.page_number_footer = matches!(profile, ClassProfile::Article | ClassProfile::Report);
        let default_font_size = if self.is_beamer { 11.0 } else { 10.0 };
        let font_size = font_size.unwrap_or(default_font_size);
        self.options.body.size = Twips::from_pt(font_size);
        self.options.page_setup.columns = if columns { 2 } else { 1 };
        self.options.page_setup.column_gap = Twips::from_pt(10.0);
        if matches!(class_name.as_str(), "article" | "report" | "book") {
            self.paragraph_indent = class_paragraph_indent(font_size, columns);
            self.paragraph_skip = Twips::ZERO;
        }

        let default_paper = if self.is_beamer {
            beamer_paper_size(&values)
        } else if profile == ClassProfile::Letter {
            paper_dimensions("letterpaper").expect("US letter paper dimensions")
        } else {
            paper_dimensions("a4paper").expect("A4 paper dimensions")
        };
        self.paper_size = paper.map(|(_, size)| size).unwrap_or(default_paper);
        self.landscape = landscape.unwrap_or(self.is_beamer);
        self.apply_page_dimensions();
        self.apply_class_margins(profile, font_size, columns);
        self.sync_page_setup();
    }

    fn apply_geometry(&mut self, options: Option<&str>) {
        let Some(options) = options else {
            return;
        };
        let values = option_values(Some(options));
        for value in &values {
            if let Some(size) = paper_dimensions(value) {
                self.paper_size = size;
            }
            match value.as_str() {
                "landscape" => self.landscape = true,
                "portrait" => self.landscape = false,
                _ => {}
            }
        }
        self.apply_page_dimensions();
        let style = self.options.body.clone();
        let context = self.image_context(&style);
        for value in values {
            let (key, value) = match value.split_once('=') {
                Some((key, value)) => (key.trim(), Some(value.trim())),
                None => (value.as_str(), None),
            };
            match key {
                "margin" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins = Margins::uniform(length);
                    }
                }
                "hmargin" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.left = length;
                        self.options.page_setup.margins.right = length;
                    }
                }
                "vmargin" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.top = length;
                        self.options.page_setup.margins.bottom = length;
                    }
                }
                "left" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.left = length;
                    }
                }
                "right" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.right = length;
                    }
                }
                "top" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.top = length;
                    }
                }
                "bottom" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.margins.bottom = length;
                    }
                }
                "textwidth" => {
                    if let Some(width) = value.and_then(|value| parse_length(value, &context)) {
                        let remaining = (self.options.page_setup.width.0 - width.0).max(0);
                        self.options.page_setup.margins.left = Twips(remaining / 2);
                        self.options.page_setup.margins.right = Twips(remaining - remaining / 2);
                    }
                }
                "textheight" => {
                    if let Some(height) = value.and_then(|value| parse_length(value, &context)) {
                        let remaining = (self.options.page_setup.height.0 - height.0).max(0);
                        self.options.page_setup.margins.top = Twips(remaining / 2);
                        self.options.page_setup.margins.bottom = Twips(remaining - remaining / 2);
                    }
                }
                "twocolumn" => self.options.page_setup.columns = 2,
                "onecolumn" => self.options.page_setup.columns = 1,
                "columnsep" => {
                    if let Some(length) = value.and_then(|value| parse_length(value, &context)) {
                        self.options.page_setup.column_gap = length;
                    }
                }
                _ => {}
            }
        }
        self.sync_page_setup();
    }

    fn apply_hypersetup(&mut self, options: &str) {
        for part in split_box_option_parts(options) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (key, value) = match split_list_option(part) {
                Some((key, value)) => (
                    key.trim().to_ascii_lowercase(),
                    Some(strip_outer_braces(value)),
                ),
                None => (part.to_ascii_lowercase(), None),
            };
            match key.as_str() {
                "colorlinks" => {
                    let enabled = option_flag_enabled(value.as_deref());
                    self.hyper_colorlinks = enabled;
                    if enabled {
                        self.hyper_hidelinks = false;
                    }
                }
                "hidelinks" => {
                    let enabled = option_flag_enabled(value.as_deref());
                    self.hyper_hidelinks = enabled;
                    if enabled {
                        self.hyper_colorlinks = false;
                    }
                }
                "urlcolor" => {
                    if let Some(value) = value {
                        let value = value.trim();
                        self.hyper_url_color = (!value.is_empty()).then(|| value.to_owned());
                    }
                }
                "pdfinfo" => {
                    if let Some(value) = value {
                        self.apply_pdfinfo(&value);
                    }
                }
                "pdftitle" | "pdfauthor" | "pdfsubject" | "pdfkeywords" | "pdfcreator"
                | "pdfcreationdate" | "pdfmoddate" => {
                    if let Some(value) = value {
                        let metadata_key = key.trim_start_matches("pdf");
                        self.apply_pdf_metadata(metadata_key, &value);
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_pdfinfo(&mut self, options: &str) {
        for part in split_box_option_parts(options) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((key, value)) = split_list_option(part) {
                let key = key.trim().to_ascii_lowercase();
                let value = strip_outer_braces(value);
                self.apply_pdf_metadata(&key, &value);
            }
        }
    }

    fn apply_pdf_metadata(&mut self, key: &str, value: &str) {
        let expanded = expand_macros(value, &self.macros).0;
        let expanded = expanded.trim();
        match key {
            "title" if !expanded.is_empty() => {
                self.document.metadata.title = Some(expanded.to_owned());
            }
            "author" if !expanded.is_empty() => {
                self.document.metadata.author = Some(expanded.to_owned());
            }
            "subject" if !expanded.is_empty() => {
                self.document.metadata.subject = Some(expanded.to_owned());
            }
            "creator" if !expanded.is_empty() => {
                self.document.metadata.creator = Some(expanded.to_owned());
            }
            "keywords" => {
                let keywords = expanded
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|keyword| !keyword.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if !keywords.is_empty() {
                    self.document.metadata.keywords = keywords;
                }
            }
            "creationdate" => {
                if let Some(created) = parse_pdf_date(expanded) {
                    self.document.metadata.created = Some(created);
                }
            }
            "moddate" => {
                if let Some(modified) = parse_pdf_date(expanded) {
                    self.document.metadata.modified = Some(modified);
                }
            }
            _ => {}
        }
    }

    fn external_link_style(&self, base: &TextStyle) -> TextStyle {
        let mut style = base.clone();
        if !self.hyper_colorlinks || self.hyper_hidelinks {
            return style;
        }
        let color = match self.hyper_url_color.as_deref() {
            Some(specification) => resolve_color_expression(&self.colors, specification),
            None => named_color("magenta"),
        };
        if let Some(color) = color {
            style.color = color;
        }
        style
    }

    fn apply_class_margins(&mut self, profile: ClassProfile, font_size: f64, columns: bool) {
        let page_width = self.paper_size.0;
        let margin = match profile {
            ClassProfile::Article | ClassProfile::Report | ClassProfile::Book => {
                let text_width = class_text_width(page_width, font_size, columns);
                if profile == ClassProfile::Book {
                    let left = Twips::from_mm(35.0);
                    let right = (page_width - left - text_width).max(Twips::from_mm(15.0));
                    Margins {
                        top: Twips::from_mm(44.0),
                        right,
                        bottom: Twips::from_mm(44.0),
                        left,
                    }
                } else {
                    let side = ((page_width.0 - text_width.0).max(0) / 2).max(0);
                    Margins {
                        top: Twips::from_mm(44.0),
                        right: Twips((page_width.0 - text_width.0).max(0) - side),
                        bottom: Twips::from_mm(44.0),
                        left: Twips(side),
                    }
                }
            }
            ClassProfile::Letter => Margins::uniform(Twips(1440)),
            ClassProfile::Beamer => Margins::uniform(Twips::from_mm(10.0)),
            ClassProfile::Unknown => return,
        };
        self.options.page_setup.margins = margin;
    }

    fn apply_page_dimensions(&mut self) {
        let (width, height) = self.paper_size;
        if self.landscape {
            self.options.page_setup.width = height;
            self.options.page_setup.height = width;
        } else {
            self.options.page_setup.width = width;
            self.options.page_setup.height = height;
        }
    }

    fn sync_page_setup(&mut self) {
        self.document.sections[0].setup = self.options.page_setup;
        self.document.styles.default_character = self.options.body.clone();
    }

    fn parse_block_lines(&mut self) {
        let mut paragraph = String::new();
        while self.index < self.lines.len() {
            let mut line = self.lines[self.index].trim().to_owned();
            self.index += 1;
            if is_layout_setup_line(&line) {
                continue;
            }
            if let Some((name, position)) = leading_command(&line)
                && name == "noindent"
            {
                let chars: Vec<char> = line.chars().collect();
                line = chars[position..]
                    .iter()
                    .collect::<String>()
                    .trim_start()
                    .to_owned();
                self.suppress_next_indent = true;
                if line.is_empty() {
                    continue;
                }
            }
            if let Some((name, value, remainder)) = split_simple_assignment(&line) {
                if name == "StartingDayNumber"
                    && let Ok(day) = value.trim().parse::<u8>()
                    && (1..=7).contains(&day)
                {
                    self.calendar_start_day = day;
                }
                if remainder.is_empty() {
                    continue;
                }
                line = remainder;
            }
            if line.is_empty() {
                if !has_unclosed_brace_group(&paragraph) {
                    self.flush_paragraph(&mut paragraph);
                }
                continue;
            }
            if let Some(heading_line) = environment_heading_line(&line) {
                line = heading_line;
            }
            if let Some((environment, rest)) = parse_environment_start(&line) {
                self.flush_paragraph(&mut paragraph);
                let (content, trailing) = self.collect_environment(&environment, &rest);
                self.handle_environment(&environment, &content);
                if is_display_math_environment(&environment) {
                    self.insert_trailing_environment_text(trailing);
                }
                continue;
            }
            if line.starts_with("\\end{") {
                self.flush_paragraph(&mut paragraph);
                continue;
            }
            let heading = parse_heading_line(&line, self.uses_chapters)
                .or_else(|| self.collect_multiline_heading(&line));
            if let Some(heading) = heading {
                self.flush_paragraph(&mut paragraph);
                // Suppressed heading levels still advance counters so labels on
                // those headings resolve; only the displayed number is hidden.
                let counter_number = if heading.starred {
                    None
                } else {
                    Some(self.next_heading_number(heading.level))
                };
                let display_number =
                    if heading.starred || !self.heading_number_visible(heading.level) {
                        None
                    } else {
                        counter_number.clone()
                    };
                self.last_label_target = counter_number;
                self.register_labels(&heading.labels);
                if self.is_beamer {
                    if let Some(number) = display_number {
                        self.pending_beamer_headings.push((
                            heading.level,
                            format!("{number} {}", heading.title),
                            Some(number),
                        ));
                    }
                } else {
                    self.emit_heading(
                        heading.level,
                        &heading.title,
                        display_number.as_deref(),
                        !heading.starred,
                    );
                }
                continue;
            }
            if let Some(content) = line.strip_prefix("\\captionof") {
                self.flush_paragraph(&mut paragraph);
                self.parse_caption_of_line(content);
                continue;
            }
            if let Some(content) = strip_caption_command(&line) {
                self.flush_paragraph(&mut paragraph);
                self.parse_caption_line(content);
                continue;
            }
            if let Some((name, mut position)) = leading_command(&line) {
                match name.as_str() {
                    "newcommand" | "renewcommand" => {
                        self.flush_paragraph(&mut paragraph);
                        let chars: Vec<char> = line.chars().collect();
                        if chars.get(position) == Some(&'*') {
                            position += 1;
                        }
                        if let Some((key, definition)) =
                            parse_macro_definition(&chars, &mut position)
                        {
                            self.macros.insert(key, definition);
                        }
                        continue;
                    }
                    "maketitle" => {
                        self.flush_paragraph(&mut paragraph);
                        self.emitting_title = true;
                        self.emit_title();
                        self.emitting_title = false;
                        continue;
                    }
                    "tableofcontents" => {
                        self.flush_paragraph(&mut paragraph);
                        self.push_block(Block::Toc(TocBlock::default()));
                        continue;
                    }
                    "frame" if self.is_beamer => {
                        self.flush_paragraph(&mut paragraph);
                        let rest = line.chars().skip(position).collect::<String>();
                        let Some(content) = self.collect_first_brace_group(&rest) else {
                            self.warn(
                                DiagnosticCode::Other,
                                "frame command has no matching argument",
                            );
                            continue;
                        };
                        self.start_frame(&content);
                        continue;
                    }
                    "frametitle" => {
                        self.flush_paragraph(&mut paragraph);
                        let chars: Vec<char> = line.chars().collect();
                        let mut position = position;
                        let _ = take_optional(&chars, &mut position);
                        if let Some(title) = take_argument(&chars, &mut position) {
                            self.emit_frame_title(&title);
                        }
                        continue;
                    }
                    "framesubtitle" => {
                        self.flush_paragraph(&mut paragraph);
                        let chars: Vec<char> = line.chars().collect();
                        let mut position = position;
                        if let Some(subtitle) = take_argument(&chars, &mut position) {
                            self.emit_frame_subtitle(&subtitle);
                        }
                        continue;
                    }
                    "titlepage" => {
                        self.flush_paragraph(&mut paragraph);
                        self.emitting_title = true;
                        self.emit_title();
                        self.emitting_title = false;
                        continue;
                    }
                    "newpage" | "clearpage" | "pagebreak" => {
                        self.flush_paragraph(&mut paragraph);
                        self.push_block(Block::PageBreak);
                        continue;
                    }
                    "pagestyle" => {
                        self.flush_paragraph(&mut paragraph);
                        if !self.body_content_started {
                            let chars: Vec<char> = line.chars().collect();
                            if let Some(style) = take_argument(&chars, &mut position) {
                                self.set_page_style(&style);
                            }
                        }
                        continue;
                    }
                    "thispagestyle" => {
                        self.flush_paragraph(&mut paragraph);
                        if !self.body_content_started {
                            let chars: Vec<char> = line.chars().collect();
                            if let Some(style) = take_argument(&chars, &mut position) {
                                self.record_first_page_style(&style);
                            }
                        }
                        continue;
                    }
                    "centering" | "smallskip" | "medskip" | "bigskip" | "hfill" | "vfill"
                    | "columnbreak" => {
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some((position, environment, rest)) = inline_display_math_environment(&line) {
                let prefix = line[..position].trim_end().to_owned();
                if !prefix.is_empty()
                    && !has_unclosed_brace_group(&prefix)
                    && !has_unclosed_brace_group(&paragraph)
                {
                    if !paragraph.is_empty() {
                        paragraph.push('\n');
                    }
                    paragraph.push_str(&prefix);
                    self.flush_paragraph(&mut paragraph);
                    let (content, trailing) = self.collect_environment(&environment, &rest);
                    self.handle_environment(&environment, &content);
                    self.insert_trailing_environment_text(trailing);
                    continue;
                }
            }
            if !paragraph.is_empty() {
                paragraph.push('\n');
            }
            paragraph.push_str(&line);
        }
        self.flush_paragraph(&mut paragraph);
    }

    fn insert_trailing_environment_text(&mut self, trailing: String) {
        let trailing = trailing.trim_start();
        if !trailing.is_empty() {
            self.lines.insert(self.index, trailing.to_owned());
        }
    }

    fn collect_environment(&mut self, environment: &str, rest: &str) -> (String, String) {
        let start_token = format!("\\begin{{{environment}}}");
        let end_token = format!("\\end{{{environment}}}");
        let mut content = String::new();
        let mut depth = 1usize;
        if !rest.is_empty()
            && let Some(trailing) =
                scan_environment_segment(rest, &start_token, &end_token, &mut depth, &mut content)
        {
            return (content, trailing);
        }
        let mut started = !rest.is_empty();
        while self.index < self.lines.len() {
            let line = self.lines[self.index].clone();
            self.index += 1;
            if started {
                content.push('\n');
            }
            let trailing =
                scan_environment_segment(&line, &start_token, &end_token, &mut depth, &mut content);
            started = true;
            if let Some(trailing) = trailing {
                return (content, trailing);
            }
        }
        self.warn(
            DiagnosticCode::Other,
            format!("environment {environment} has no matching \\end"),
        );
        (content, String::new())
    }

    fn handle_environment(&mut self, environment: &str, content: &str) {
        match environment {
            "itemize" => self.parse_list(content, ListKind::Itemize),
            "enumerate" => self.parse_list(content, ListKind::Enumerate),
            "description" => self.parse_list(content, ListKind::Description),
            "quote" | "quotation" => {
                let text = content.split_whitespace().collect::<Vec<_>>().join(" ");
                let style = self.paragraph_style();
                let mut paragraph = Paragraph::new(style.clone());
                paragraph.style.left_indent = Twips::from_mm(6.0);
                paragraph.style.right_indent = Twips::from_mm(2.0);
                paragraph
                    .runs
                    .push(Inline::Text(TextRun::new("▏ ", self.options.body.clone())));
                paragraph
                    .runs
                    .extend(self.parse_inlines(&text, &self.options.body.clone()));
                self.push_block(Block::Paragraph(paragraph));
            }
            "tcolorbox" | "mdframed" | "framed" => {
                self.emit_box_environment(environment, content);
            }
            "minipage" => self.emit_minipage(content),
            "wrapfigure" | "wraptable" => self.emit_wrap_environment(content),
            "calendar" => self.emit_calendar(content),
            "center" | "flushleft" | "flushright" => {
                let align = match environment {
                    "center" => Align::Center,
                    "flushright" => Align::Right,
                    _ => Align::Left,
                };
                let previous = self.alignment_override.replace(align);
                self.parse_fragment(content);
                self.alignment_override = previous;
            }
            "verbatim" | "lstlisting" => self.emit_verbatim(content),
            "multicols" | "multicols*" => {
                self.emit_multicols(content, environment.ends_with('*'));
            }
            "equation" | "equation*" => {
                self.emit_equation_environment(content, environment);
            }
            "displaymath" | "math" => {
                self.emit_display_math(content.trim());
            }
            "align" | "align*" | "gather" | "gather*" | "multline" | "multline*" | "eqnarray"
            | "eqnarray*" => {
                self.emit_equation_environment(content, environment);
            }
            "figure" | "figure*" => {
                let content = strip_placement(content);
                let previous = self.caption_kind.replace(CaptionKind::Figure);
                let previous_subfigure_count = self.subfigure_count;
                self.subfigure_count = 0;
                self.begin_capture();
                self.parse_fragment(content);
                let blocks = self.end_capture();
                self.subfigure_count = previous_subfigure_count;
                self.caption_kind = previous;
                for block in blocks {
                    self.push_block(block);
                }
            }
            "table" | "table*" => {
                let content = strip_placement(content);
                let previous = self.caption_kind.replace(CaptionKind::Table);
                self.parse_fragment(content);
                self.caption_kind = previous;
            }
            "subfigure" => {
                let (placement, width, content) = subfigure_arguments(content);
                let style = self.options.body.clone();
                let context = self.image_context(&style);
                let resolved_width = width
                    .as_deref()
                    .and_then(|value| parse_length(value.trim(), &context));
                let cell_width = resolved_width
                    .or(self.line_width_override)
                    .unwrap_or(context.text_width);
                let vertical_align = match placement.as_deref().map(str::trim) {
                    Some("b") => VerticalAlign::Bottom,
                    Some("t") => VerticalAlign::Top,
                    _ => VerticalAlign::Center,
                };
                let previous = self.caption_kind.replace(CaptionKind::SubFigure);
                let previous_width = self.line_width_override;
                if let Some(width) = resolved_width {
                    self.line_width_override = Some(width);
                }
                self.begin_capture();
                self.parse_fragment(&content);
                let blocks = self.end_capture();
                self.line_width_override = previous_width;
                self.caption_kind = previous;
                self.push_row_cell(
                    RowCell {
                        width: cell_width,
                        blocks,
                        vertical_align,
                    },
                    context.text_width,
                );
            }
            "frame" if self.is_beamer => self.start_frame(content),
            "abstract" | "document" => self.parse_fragment(content),
            "tabular" | "tabular*" | "tabularx" | "longtable" => {
                self.parse_tabular(content, environment);
            }
            other => {
                self.warn(
                    DiagnosticCode::Unsupported,
                    format!("unsupported LaTeX environment: {other}"),
                );
                self.parse_fragment(content);
            }
        }
    }

    fn parse_fragment(&mut self, text: &str) {
        let saved_lines = std::mem::replace(
            &mut self.lines,
            text.lines().map(str::to_owned).collect::<Vec<_>>(),
        );
        let saved_index = std::mem::replace(&mut self.index, 0);
        self.parse_block_lines();
        self.lines = saved_lines;
        self.index = saved_index;
    }

    fn start_frame(&mut self, content: &str) {
        let (title, body) = split_frame_header(content);
        if self.frame_count > 0 {
            self.push_block(Block::PageBreak);
        }
        self.frame_count += 1;
        self.flush_beamer_headings();
        if let Some(title) = title {
            self.emit_frame_title(&title);
        }
        self.parse_fragment(&body);
    }

    fn flush_beamer_headings(&mut self) {
        for (level, title, target) in std::mem::take(&mut self.pending_beamer_headings) {
            let style = TextStyle {
                size: Twips::from_pt(1.0),
                color: Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 0,
                    source: None,
                },
                ..self.options.body.clone()
            };
            let mut paragraph_style = self.paragraph_style();
            paragraph_style.space_before = Twips::ZERO;
            paragraph_style.space_after = Twips::ZERO;
            paragraph_style.line_spacing = LineSpacing::Single;
            let mut paragraph = Paragraph::new(paragraph_style);
            paragraph.heading_level = Some(level);
            paragraph.style.keep_with_next = false;
            self.last_label_target = target;
            paragraph.runs = self.parse_inlines(&title, &style);
            self.push_block(Block::Paragraph(paragraph));
        }
    }

    fn next_heading_number(&mut self, level: u8) -> String {
        let index = usize::from(level.saturating_sub(1)).min(self.section_counters.len() - 1);
        self.section_counters[index] += 1;
        for counter in &mut self.section_counters[index + 1..] {
            *counter = 0;
        }
        self.section_counters[..=index]
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(".")
    }

    fn heading_number_visible(&self, level: u8) -> bool {
        let Some(secnumdepth) = self.secnumdepth else {
            return true;
        };
        let depth = i32::from(level) - if self.uses_chapters { 1 } else { 0 };
        depth <= secnumdepth
    }

    fn collect_multiline_heading(&mut self, line: &str) -> Option<ParsedHeading> {
        if !has_unclosed_brace_group(line) {
            return None;
        }
        let mut combined = line.to_owned();
        let mut end = self.index;
        for _ in 0..64 {
            if end >= self.lines.len() {
                return None;
            }
            let next = self.lines[end].trim();
            if next.is_empty() {
                return None;
            }
            combined.push('\n');
            combined.push_str(next);
            end += 1;
            if !has_unclosed_brace_group(&combined) {
                let mut heading = parse_heading_line(&combined, self.uses_chapters)?;
                heading.title = heading.title.replace('\n', " ");
                self.index = end;
                return Some(heading);
            }
        }
        None
    }

    fn register_labels(&mut self, labels: &[String]) {
        let Some(target) = self.last_label_target.clone() else {
            for label in labels {
                self.warn(
                    DiagnosticCode::Other,
                    format!("label has no preceding numbered element: {label}"),
                );
            }
            return;
        };
        for label in labels {
            self.labels.insert(label.clone(), target.clone());
        }
    }

    fn collect_first_brace_group(&mut self, initial: &str) -> Option<String> {
        let mut text = initial.to_owned();
        loop {
            if let Some((content, _)) = extract_first_group(&text) {
                return Some(content);
            }
            if self.index >= self.lines.len() {
                return None;
            }
            text.push('\n');
            text.push_str(&self.lines[self.index]);
            self.index += 1;
        }
    }

    fn emit_frame_title(&mut self, title: &str) {
        let style = TextStyle {
            size: Twips::from_pt(14.4),
            bold: true,
            ..self.options.body.clone()
        };
        let mut paragraph_style = self.paragraph_style();
        paragraph_style.line_spacing = LineSpacing::MultipleEm(1.0);
        paragraph_style.space_after = Twips::from_pt(10.0);
        let mut paragraph = Paragraph::new(paragraph_style);
        paragraph.runs = self.parse_inlines(title, &style);
        self.push_block(Block::Paragraph(paragraph));
    }

    fn emit_frame_subtitle(&mut self, subtitle: &str) {
        let style = TextStyle {
            size: Twips::from_pt(12.0),
            italic: true,
            ..self.options.body.clone()
        };
        let mut paragraph_style = self.paragraph_style();
        paragraph_style.line_spacing = LineSpacing::MultipleEm(1.0);
        paragraph_style.space_after = Twips::from_pt(8.0);
        let mut paragraph = Paragraph::new(paragraph_style);
        paragraph.runs = self.parse_inlines(subtitle, &style);
        self.push_block(Block::Paragraph(paragraph));
    }

    fn parse_list(&mut self, content: &str, kind: ListKind) {
        let depth = self.list_depth;
        let counter_depth = depth.min(self.list_counters.len() - 1);
        let content = strip_layout_setup_lines(content);
        let (local_spec, body) = split_list_options(&content, kind);
        let mut spec = self.list_specs[kind.index()].clone();
        if local_spec.label.is_some() {
            spec.label = local_spec.label;
            spec.legacy_label = None;
        } else if local_spec.legacy_label.is_some() {
            spec.legacy_label = local_spec.legacy_label;
            spec.label = None;
        }
        if local_spec.start.is_some() {
            spec.start = local_spec.start;
        }
        spec.resume |= local_spec.resume;
        let item_style = self.paragraph_style();
        self.list_depth = depth + 1;
        let mut counter = if kind == ListKind::Enumerate {
            spec.start
                .or_else(|| {
                    (spec.resume && self.list_counters[counter_depth] > 0)
                        .then_some(self.list_counters[counter_depth])
                })
                .unwrap_or(1)
                .max(1)
        } else {
            1
        };
        let mut remaining = body;
        if let Some((environment, inner, rest)) = split_leading_multicols(&remaining) {
            let starred = environment.ends_with('*');
            let (columns, column_gap, balanced, inner_body) =
                self.multicols_parameters(&inner, starred);
            if inner_body.trim_start().starts_with("\\item") {
                let items = split_items(&inner_body);
                self.begin_capture();
                self.emit_list_items(items, kind, depth, &spec, &item_style, &mut counter);
                let blocks = self.end_capture();
                self.push_block(Block::Columns(ColumnsBlock {
                    columns,
                    column_gap,
                    balanced,
                    blocks,
                }));
                remaining = strip_leading_layout_commands(&rest);
            }
        }
        let items = split_items(&remaining);
        self.emit_list_items(items, kind, depth, &spec, &item_style, &mut counter);
        if kind == ListKind::Enumerate {
            self.list_counters[counter_depth] = counter;
        }
        self.list_depth = depth;
    }

    fn emit_list_items(
        &mut self,
        items: Vec<ListItem>,
        kind: ListKind,
        depth: usize,
        spec: &ListSpec,
        item_style: &ParaStyle,
        counter: &mut u32,
    ) {
        for item in items {
            let value = if kind == ListKind::Enumerate {
                let value = *counter;
                *counter += 1;
                value
            } else {
                0
            };
            let marker = if let Some(label) = item.label.as_deref() {
                normalize_list_marker(&format_list_label(label, value as usize))
            } else {
                match kind {
                    ListKind::Itemize | ListKind::Enumerate => normalize_list_marker(
                        &format_list_label(&list_pattern(spec, kind, depth), value as usize),
                    ),
                    ListKind::Description => String::new(),
                }
            };
            self.emit_list_item(
                &item.content,
                depth,
                &marker,
                item_style,
                kind == ListKind::Description,
            );
        }
    }

    fn emit_list_item(
        &mut self,
        content: &str,
        depth: usize,
        marker: &str,
        item_style: &ParaStyle,
        marker_bold: bool,
    ) {
        let segments = split_list_body(content);
        let marker_style = if marker_bold {
            TextStyle {
                bold: true,
                ..self.options.body.clone()
            }
        } else {
            self.options.body.clone()
        };
        let mut pending_marker = Some(marker.to_owned());
        for segment in segments {
            match segment {
                ListSegment::Text(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let pending = pending_marker.take();
                    let has_marker = pending.as_deref().is_some_and(|marker| !marker.is_empty());
                    let mut style = item_style.clone();
                    style.left_indent = Twips::from_mm(6.0 + depth as f64 * 6.0);
                    style.first_line_indent = if has_marker {
                        Twips::from_mm(-4.0)
                    } else {
                        Twips::ZERO
                    };
                    style.space_after = Twips::from_pt(2.0);
                    let mut paragraph = Paragraph::new(style);
                    if let Some(marker) = pending.filter(|marker| !marker.is_empty()) {
                        paragraph
                            .runs
                            .push(Inline::Text(TextRun::new(marker, marker_style.clone())));
                    }
                    paragraph
                        .runs
                        .extend(self.parse_inlines(text.trim(), &self.options.body.clone()));
                    if !paragraph.runs.is_empty() {
                        self.push_block(Block::Paragraph(paragraph));
                    }
                }
                ListSegment::Environment {
                    environment,
                    content,
                } => {
                    if let Some(marker) = pending_marker.take().filter(|marker| !marker.is_empty())
                    {
                        let mut style = item_style.clone();
                        style.left_indent = Twips::from_mm(6.0 + depth as f64 * 6.0);
                        style.first_line_indent = Twips::from_mm(-4.0);
                        style.space_after = Twips::from_pt(2.0);
                        let mut paragraph = Paragraph::new(style);
                        paragraph
                            .runs
                            .push(Inline::Text(TextRun::new(marker, marker_style.clone())));
                        self.push_block(Block::Paragraph(paragraph));
                    }
                    self.handle_environment(&environment, &content);
                }
            }
        }
        if let Some(marker) = pending_marker.filter(|marker| !marker.is_empty()) {
            let mut style = item_style.clone();
            style.left_indent = Twips::from_mm(6.0 + depth as f64 * 6.0);
            style.first_line_indent = Twips::from_mm(-4.0);
            style.space_after = Twips::from_pt(2.0);
            let mut paragraph = Paragraph::new(style);
            paragraph
                .runs
                .push(Inline::Text(TextRun::new(marker, marker_style.clone())));
            self.push_block(Block::Paragraph(paragraph));
        }
    }

    fn parse_tabular(&mut self, content: &str, environment: &str) {
        let chars: Vec<char> = content.trim_start().chars().collect();
        let mut position = 0usize;
        if chars.first() == Some(&'[') {
            let _ = take_optional(&chars, &mut position);
        }
        let style = self.options.body.clone();
        let context = self.image_context(&style);
        let mut table_width = TableWidth::Percent(100.0);
        let mut autofit = false;
        if matches!(environment, "tabular*" | "tabularx")
            && let Some(width) = take_argument(&chars, &mut position)
            && let Some(width) = parse_length(width.trim(), &context)
        {
            table_width = TableWidth::Twips(width);
        } else if matches!(environment, "tabular" | "longtable") {
            table_width = TableWidth::Auto;
            autofit = true;
        }
        let Some(spec) = take_argument(&chars, &mut position) else {
            self.warn(DiagnosticCode::Other, "tabular has no column specification");
            return;
        };
        let (mut column_specs, vertical_rules) = parse_table_columns(&spec, &context);
        if column_specs.is_empty() {
            column_specs.push(TableColumnSpec {
                width: ColumnWidth::Weight(1),
                align: Align::Left,
                vertical: VerticalAlign::Top,
            });
        }
        let columns = column_specs.len();
        let body = chars[position..].iter().collect::<String>();
        let table_data = parse_table_data(&body);
        let mut table = Table::new(
            column_specs
                .iter()
                .map(|spec| Column { width: spec.width })
                .collect(),
        );
        table.width = table_width;
        table.autofit = autofit;
        table.alignment = Align::Center;
        table.cell_padding = Margins::uniform(Twips::from_mm(1.5));
        table.header_rows = table_data.header_rows;
        if vertical_rules {
            table.borders.vertical = Some(Border::default());
        }

        let mut active_multirow = vec![0usize; columns];
        let total_rows = table_data.rows.len();
        for (row_index, raw_row) in table_data.rows.iter().enumerate() {
            let (row_shading, row_content) = self.take_leading_color_command(raw_row, "rowcolor");
            let raw_cells = split_table_cells(&row_content)
                .into_iter()
                .map(|cell| parse_raw_table_cell(&cell))
                .collect::<Vec<_>>();
            if table.autofit {
                let mut natural_column = 0usize;
                for raw in &raw_cells {
                    if raw.natural_width
                        && raw.span == 1
                        && natural_column < columns
                        && matches!(table.columns[natural_column].width, ColumnWidth::Twips(_))
                    {
                        table.columns[natural_column].width = ColumnWidth::Weight(1);
                    }
                    natural_column += raw.span.max(1);
                    if natural_column >= columns {
                        break;
                    }
                }
            }
            let mut cells = Vec::new();
            let mut column = 0usize;
            for raw in raw_cells {
                if column >= columns {
                    break;
                }
                let (cell_shading, cell_text) =
                    self.take_leading_color_command(&raw.text, "cellcolor");
                if raw.multirow > 0 {
                    let spec = &column_specs[column];
                    let mut cell = self.make_table_cell(
                        &cell_text,
                        raw.align.unwrap_or(spec.align),
                        VerticalAlign::Center,
                        1,
                        VMerge::Restart,
                    );
                    cell.shading = cell_shading;
                    cells.push(cell);
                    active_multirow[column] = active_multirow[column].max(raw.multirow - 1);
                    column += 1;
                } else if active_multirow[column] > 0 {
                    let span = raw.span.min(columns - column).max(1);
                    let mut cell = Cell::new(Vec::new())
                        .with_span(span as u32)
                        .with_v_merge(VMerge::Continue);
                    cell.vertical_align = column_specs[column].vertical;
                    cell.shading = cell_shading;
                    cells.push(cell);
                    for active in &mut active_multirow[column..column + span] {
                        *active = active.saturating_sub(1);
                    }
                    column += span;
                } else {
                    let span = raw.span.min(columns - column).max(1);
                    let spec = &column_specs[column];
                    let mut cell = self.make_table_cell(
                        &cell_text,
                        raw.align.unwrap_or(spec.align),
                        spec.vertical,
                        span,
                        VMerge::None,
                    );
                    cell.shading = cell_shading;
                    cells.push(cell);
                    column += span;
                }
            }
            while column < columns {
                let spec = &column_specs[column];
                if active_multirow[column] > 0 {
                    let mut cell = Cell::new(Vec::new()).with_v_merge(VMerge::Continue);
                    cell.vertical_align = spec.vertical;
                    cells.push(cell);
                    active_multirow[column] -= 1;
                } else {
                    cells.push(self.make_table_cell(
                        "",
                        spec.align,
                        spec.vertical,
                        1,
                        VMerge::None,
                    ));
                }
                column += 1;
            }
            if row_shading.is_some() {
                for cell in &mut cells {
                    if cell.shading.is_none() {
                        cell.shading = row_shading.clone();
                    }
                }
            }
            let mut row = Row::new(cells);
            row.is_header = row_index < table_data.header_rows as usize;
            let top_border = (row_index == 0 && table_data.has_top)
                || table_data.horizontal_rule_rows.contains(&row_index);
            let bottom_border = row_index + 1 == total_rows && table_data.has_bottom;
            if top_border || bottom_border {
                for cell in &mut row.cells {
                    if top_border {
                        cell.borders.top = Some(Border::default());
                    }
                    if bottom_border {
                        cell.borders.bottom = Some(Border::default());
                    }
                }
            }
            table.rows.push(row);
        }
        if !table.rows.is_empty() {
            self.push_block(Block::Table(table));
        }
    }

    /// Render the small, commonly used `calendar.sty` environment as a
    /// seven-column grid. The package builds a tabularx with one cell per day,
    /// so this maps its day cells to a Flow IR table instead of requiring a
    /// package parser.
    fn emit_calendar(&mut self, content: &str) {
        let chars: Vec<char> = content.chars().collect();
        let mut index = 0usize;
        let mut table_width = TableWidth::Percent(100.0);
        let mut argument_position = index;
        skip_whitespace(&chars, &mut argument_position);
        if chars.get(argument_position) == Some(&'{')
            && let Some(width_spec) = take_group(&chars, &mut argument_position)
        {
            index = argument_position;
            if let Some(width) = parse_length(
                width_spec.trim(),
                &self.image_context(&self.options.body.clone()),
            ) {
                table_width = TableWidth::Twips(width);
            }
        }

        let mut days = Vec::new();
        while index < chars.len() {
            if chars[index] != '\\' {
                index += 1;
                continue;
            }
            index += 1;
            let command = parse_command_name(&chars, &mut index);
            match command.as_str() {
                "day" => {
                    let header = take_argument(&chars, &mut index).unwrap_or_default();
                    let events = take_argument(&chars, &mut index).unwrap_or_default();
                    days.push(CalendarDay {
                        header,
                        events,
                        blank: false,
                    });
                }
                "BlankDay" => days.push(CalendarDay {
                    header: String::new(),
                    events: String::new(),
                    blank: true,
                }),
                "finishCalendar" => break,
                _ => {}
            }
        }

        let day_names = [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        let mut header_cells = Vec::with_capacity(day_names.len());
        for (offset, _) in day_names.iter().enumerate() {
            let start = usize::from(self.calendar_start_day).saturating_sub(1);
            let day_index = (start + offset) % day_names.len();
            let mut paragraph_style = self.paragraph_style();
            paragraph_style.align = Align::Center;
            paragraph_style.first_line_indent = Twips::ZERO;
            paragraph_style.line_spacing = LineSpacing::Single;
            paragraph_style.space_after = Twips::ZERO;
            let mut paragraph = Paragraph::new(paragraph_style);
            paragraph.runs = self.parse_inlines(
                &format!("\\textsc{{{}}}", day_names[day_index]),
                &self.options.body.clone(),
            );
            let mut cell = Cell::new(vec![Block::Paragraph(paragraph)]);
            cell.vertical_align = VerticalAlign::Center;
            header_cells.push(cell);
        }
        let mut header_row = Row::new(header_cells);
        header_row.is_header = true;
        header_row.cant_split = true;

        let mut table = Table::new(
            day_names
                .iter()
                .map(|_| Column {
                    width: ColumnWidth::Weight(1),
                })
                .collect(),
        );
        table.width = table_width;
        table.alignment = Align::Center;
        table.cell_padding = Margins::uniform(Twips::from_pt(3.0));
        table.borders.outer = Some(Border::default());
        table.borders.vertical = Some(Border::default());
        table.borders.horizontal = Some(Border::default());
        table.header_rows = 1;
        table.rows.push(header_row);

        let mut row_cells = Vec::with_capacity(day_names.len());
        for (date, day) in (1usize..).zip(days) {
            let cell = if day.blank {
                Cell::new(Vec::new())
            } else {
                self.make_calendar_day_cell(day, date)
            };
            row_cells.push(cell);
            if row_cells.len() == day_names.len() {
                let mut row = Row::new(std::mem::take(&mut row_cells));
                row.cant_split = true;
                table.rows.push(row);
            }
        }
        if !row_cells.is_empty() {
            while row_cells.len() < day_names.len() {
                row_cells.push(Cell::new(Vec::new()));
            }
            let mut row = Row::new(row_cells);
            row.cant_split = true;
            table.rows.push(row);
        }
        self.push_block(Block::Table(table));
    }

    fn make_calendar_day_cell(&mut self, day: CalendarDay, date: usize) -> Cell {
        let mut blocks = Vec::new();

        if !day.header.trim().is_empty() {
            let mut paragraph_style = self.paragraph_style();
            paragraph_style.align = Align::Left;
            paragraph_style.first_line_indent = Twips::ZERO;
            paragraph_style.line_spacing = LineSpacing::Single;
            paragraph_style.space_after = Twips::ZERO;
            let mut text_style = self.options.body.clone();
            text_style.italic = true;
            let mut paragraph = Paragraph::new(paragraph_style);
            paragraph.runs = self.parse_inlines(day.header.trim(), &text_style);
            if !paragraph.runs.is_empty() {
                blocks.push(Block::Paragraph(paragraph));
            }
        }

        let mut date_style = self.paragraph_style();
        date_style.align = Align::Right;
        date_style.first_line_indent = Twips::ZERO;
        date_style.line_spacing = LineSpacing::Single;
        date_style.space_after = Twips::ZERO;
        let mut date_text_style = self.options.body.clone();
        date_text_style.italic = true;
        let mut date_paragraph = Paragraph::new(date_style);
        date_paragraph.runs.push(Inline::Text(TextRun::new(
            date.to_string(),
            date_text_style,
        )));
        blocks.push(Block::Paragraph(date_paragraph));

        if !day.events.trim().is_empty() {
            let events = replace_latex_command(&day.events, "daysep", " — ");
            let mut event_style = self.options.body.clone();
            if let Some(size) = font_size_command_pt("scriptsize", event_style.size.to_pt()) {
                event_style.size = Twips::from_pt(size);
            }
            let mut paragraph_style = self.paragraph_style();
            paragraph_style.align = Align::Left;
            paragraph_style.first_line_indent = Twips::ZERO;
            paragraph_style.line_spacing = LineSpacing::Single;
            paragraph_style.space_after = Twips::ZERO;
            let mut runs = self.parse_inlines(&events, &event_style);
            trim_inlines(&mut runs);
            if !runs.is_empty() {
                let mut paragraph = Paragraph::new(paragraph_style);
                paragraph.runs = runs;
                blocks.push(Block::Paragraph(paragraph));
            }
        }

        let mut cell = Cell::new(blocks);
        cell.vertical_align = VerticalAlign::Top;
        cell
    }

    fn make_table_cell(
        &mut self,
        text: &str,
        align: Align,
        vertical: VerticalAlign,
        span: usize,
        v_merge: VMerge,
    ) -> Cell {
        let mut style = self.paragraph_style();
        style.align = align;
        style.line_spacing = LineSpacing::Single;
        style.space_after = Twips::ZERO;
        let mut paragraph = Paragraph::new(style);
        paragraph
            .runs
            .extend(self.parse_inlines(text.trim(), &self.options.body.clone()));
        let mut cell = Cell::new(vec![Block::Paragraph(paragraph)])
            .with_span(span as u32)
            .with_v_merge(v_merge);
        cell.vertical_align = vertical;
        cell
    }

    fn emit_verbatim(&mut self, content: &str) {
        let mut style = self.paragraph_style();
        style.line_spacing = LineSpacing::Single;
        style.space_after = Twips::from_pt(0.0);
        for line in content.lines() {
            let mut paragraph = Paragraph::new(style.clone());
            if !line.is_empty() {
                paragraph.runs.push(Inline::Text(TextRun::new(
                    line.to_owned(),
                    self.options.code.clone(),
                )));
            }
            self.push_block(Block::Paragraph(paragraph));
        }
    }

    fn emit_multicols(&mut self, content: &str, starred: bool) {
        let (columns, column_gap, balanced, body) = self.multicols_parameters(content, starred);
        self.flush_pending_row();
        // A multicols region starts a fresh paragraph flow, so its first
        // paragraph is indented even when the region follows a heading.
        self.suppress_next_indent = false;
        self.begin_capture();
        self.parse_fragment(&body);
        let blocks = self.end_capture();
        self.push_block(Block::Columns(ColumnsBlock {
            columns,
            column_gap,
            balanced,
            blocks,
        }));
    }

    fn multicols_parameters(&mut self, content: &str, starred: bool) -> (u16, Twips, bool, String) {
        let chars: Vec<char> = content.chars().collect();
        let mut position = 0usize;
        let columns = take_argument(&chars, &mut position)
            .and_then(|value| {
                expand_macros(&value, &self.macros)
                    .0
                    .trim()
                    .parse::<u16>()
                    .ok()
            })
            .unwrap_or_else(|| {
                self.warn(
                    DiagnosticCode::Other,
                    "multicols environment has no column count; using 2",
                );
                2
            })
            .max(1);
        let _ = take_optional(&chars, &mut position);
        let body: String = chars[position..].iter().collect();
        (columns, self.options.page_setup.column_gap, !starred, body)
    }

    fn emit_minipage(&mut self, content: &str) {
        let chars: Vec<char> = content.chars().collect();
        let mut position = 0usize;
        let position_option = take_optional(&chars, &mut position);
        let _height = take_optional(&chars, &mut position);
        let _inner_position = take_optional(&chars, &mut position);
        let Some(width_spec) = take_argument(&chars, &mut position) else {
            self.warn(DiagnosticCode::Other, "minipage has no width");
            return;
        };
        let outer_context = self.image_context(&self.options.body.clone());
        let available_width = outer_context.text_width;
        let width = parse_length(width_spec.trim(), &outer_context)
            .unwrap_or_else(|| Twips::from_mm(available_width.to_mm() * 0.5));
        if width.0 <= 0 {
            self.warn(DiagnosticCode::Other, "minipage has no width");
            return;
        }
        let vertical_align = match position_option.as_deref().map(str::trim) {
            Some("t") => VerticalAlign::Top,
            Some("b") => VerticalAlign::Bottom,
            _ => VerticalAlign::Center,
        };
        let body: String = chars[position..].iter().collect();
        let previous_width = self.line_width_override;
        self.line_width_override = Some(width);
        self.begin_capture();
        self.parse_fragment(&body);
        let blocks = self.end_capture();
        let tall = minipage_body_is_tall(&body);
        self.line_width_override = previous_width;
        if blocks.is_empty() {
            return;
        }
        if tall && self.minipage_row_is_open() {
            for cell in self.take_pending_row_cells() {
                for block in cell.blocks {
                    self.push_block(block);
                }
            }
            for block in blocks {
                self.push_block(block);
            }
            return;
        }
        let join_row = !tall && (self.minipage_row_is_open() || self.next_line_is_minipage());
        if join_row {
            if !self.minipage_row_is_open() {
                self.flush_pending_row();
            }
            self.push_row_cell(
                RowCell {
                    width,
                    blocks,
                    vertical_align,
                },
                available_width,
            );
            self.set_minipage_row_open(true);
        } else {
            for block in blocks {
                self.push_block(block);
            }
        }
    }

    fn next_line_is_minipage(&self) -> bool {
        let Some(lines) = self.lines.get(self.index..) else {
            return false;
        };
        for line in lines {
            let line = line.trim();
            let candidate = line
                .strip_prefix("\\noindent")
                .map(str::trim_start)
                .unwrap_or(line);
            if candidate.is_empty() || candidate == "\\hfill" || candidate == "\\centering" {
                continue;
            }
            return candidate.starts_with("\\begin{minipage}");
        }
        false
    }

    fn emit_wrap_environment(&mut self, content: &str) {
        let chars: Vec<char> = content.chars().collect();
        let mut position = 0usize;
        let _line_count = take_optional(&chars, &mut position);
        let Some(placement) = take_argument(&chars, &mut position) else {
            self.warn(DiagnosticCode::Other, "wrapped float has no placement");
            return;
        };
        let _overhang = take_optional(&chars, &mut position);
        let Some(width_spec) = take_argument(&chars, &mut position) else {
            self.warn(DiagnosticCode::Other, "wrapped float has no width");
            return;
        };
        let context = self.image_context(&self.options.body.clone());
        let width = parse_length(width_spec.trim(), &context)
            .unwrap_or_else(|| Twips::from_mm(context.text_width.to_mm() * 0.4));
        if width.0 <= 0 {
            self.warn(DiagnosticCode::Other, "wrapped float has no width");
            return;
        }
        let placement = placement.trim().to_ascii_lowercase();
        let align = if placement.starts_with('r') || placement.starts_with('o') {
            Align::Right
        } else {
            Align::Left
        };
        let body: String = chars[position..].iter().collect();
        let previous_width = self.line_width_override;
        self.line_width_override = Some(width);
        self.begin_capture();
        self.parse_fragment(&body);
        let blocks = self.end_capture();
        self.line_width_override = previous_width;
        if blocks.is_empty() {
            return;
        }
        let block = if blocks.len() == 1 {
            blocks.into_iter().next().expect("one captured block")
        } else {
            Block::Row(RowBlock::new(vec![RowCell::new(width, blocks)]))
        };
        let mut floating = FloatingObject::new(Point::new(0.0, 0.0), block);
        floating.position_from = (PositionFrom::Paragraph, PositionFrom::Paragraph);
        floating.width = Some(width);
        floating.wrap = WrapMode::Square;
        floating.align = Some(align);
        self.pending_wrap_floats.push(floating);
    }

    fn emit_box_environment(&mut self, environment: &str, content: &str) {
        let (options, body) = if environment == "framed" {
            (None, content.to_owned())
        } else {
            let chars: Vec<char> = content.chars().collect();
            let mut position = 0usize;
            let options = take_optional(&chars, &mut position);
            (options, chars[position..].iter().collect::<String>())
        };
        let mut style = BoxStyle {
            background: None,
            frame: Some(opaque_color(0, 0, 0)),
            title_background: None,
            title_color: Some(opaque_color(255, 255, 255)),
            border_width: Twips::from_pt(0.4),
            padding: Margins::uniform(Twips::from_pt(6.0)),
            title: None,
            font_title: None,
        };
        if environment == "tcolorbox" {
            style.border_width = Twips::from_mm(0.5);
            style.background = Some(opaque_color(255, 255, 255));
            style.padding = Margins {
                top: Twips::from_mm(2.0),
                right: Twips::from_mm(4.0),
                bottom: Twips::from_mm(2.0),
                left: Twips::from_mm(4.0),
            };
        }
        if let Some(options) = options {
            let expanded = expand_macros(&options, &self.macros).0;
            for (key, value) in parse_box_options(&expanded) {
                self.apply_box_option(&key, value.as_deref(), &mut style);
            }
        }

        self.begin_capture();
        self.parse_fragment(&body);
        let body_blocks = self.end_capture();

        let mut table = Table::new(vec![Column {
            width: ColumnWidth::Weight(1),
        }]);
        table.width = TableWidth::Percent(100.0);
        table.autofit = false;
        table.alignment = Align::Left;
        table.cell_padding = Margins::uniform(Twips::ZERO);
        if let Some(frame) = style.frame.clone()
            && style.border_width.0 > 0
        {
            table.borders.outer = Some(Border {
                width: style.border_width,
                color: frame,
                ..Border::default()
            });
            table.borders.horizontal = Some(Border {
                width: Twips::ZERO,
                ..Border::default()
            });
        }

        if let Some(title) = style.title.clone().filter(|title| !title.trim().is_empty()) {
            let mut title_style = self.options.body.clone();
            title_style.bold = true;
            if let Some(color) = style.title_color.clone() {
                title_style.color = color;
            }
            let mut title_small_caps = false;
            let mut title_alignment = None;
            if let Some(code) = style.font_title.as_ref() {
                let expanded = expand_macros(code, &self.macros).0;
                self.apply_heading_style_code(
                    &expanded,
                    &mut title_style,
                    &mut title_small_caps,
                    &mut title_alignment,
                );
            }
            let mut paragraph = Paragraph::new(ParaStyle {
                align: title_alignment.unwrap_or(Align::Left),
                line_spacing: LineSpacing::Single,
                space_before: Twips::ZERO,
                space_after: Twips::ZERO,
                ..self.paragraph_style()
            });
            paragraph.runs = self.parse_inlines_styled(&title, &title_style, title_small_caps);
            let mut cell = Cell::new(vec![Block::Paragraph(paragraph)]);
            cell.shading = style
                .title_background
                .clone()
                .or_else(|| style.frame.clone());
            cell.padding = Some(style.padding);
            table.rows.push(Row::new(vec![cell]));
        }

        let mut body_cell = Cell::new(body_blocks);
        body_cell.shading = style.background.clone();
        body_cell.padding = Some(style.padding);
        table.rows.push(Row::new(vec![body_cell]));
        self.push_block(Block::Table(table));
    }

    fn apply_box_option(&mut self, key: &str, value: Option<&str>, style: &mut BoxStyle) {
        let value = value.unwrap_or("").trim();
        let context_style = self.options.body.clone();
        match key {
            "title" | "frametitle" => {
                if !value.is_empty() {
                    style.title = Some(value.to_owned());
                }
            }
            "colback" | "backgroundcolor" => {
                if let Some(color) = self.resolve_color(value, None) {
                    style.background = Some(color);
                } else if !value.is_empty() {
                    self.warn(
                        DiagnosticCode::Unsupported,
                        format!("unsupported LaTeX color: {value}"),
                    );
                }
            }
            "colframe" | "linecolor" => {
                if let Some(color) = self.resolve_color(value, None) {
                    style.frame = Some(color);
                } else if !value.is_empty() {
                    self.warn(
                        DiagnosticCode::Unsupported,
                        format!("unsupported LaTeX color: {value}"),
                    );
                }
            }
            "colbacktitle" => {
                if let Some(color) = self.resolve_color(value, None) {
                    style.title_background = Some(color);
                }
            }
            "coltitle" => {
                if let Some(color) = self.resolve_color(value, None) {
                    style.title_color = Some(color);
                }
            }
            "fonttitle" => {
                if !value.is_empty() {
                    style.font_title = Some(value.to_owned());
                }
            }
            "boxrule" | "linewidth" => {
                if let Some(length) = self.parse_dimension_argument(value, &context_style) {
                    style.border_width = length;
                }
            }
            "left" | "innerleftmargin" => {
                if let Some(length) = self.parse_dimension_argument(value, &context_style) {
                    style.padding.left = length;
                }
            }
            "right" | "innerrightmargin" => {
                if let Some(length) = self.parse_dimension_argument(value, &context_style) {
                    style.padding.right = length;
                }
            }
            "top" | "innertopmargin" => {
                if let Some(length) = self.parse_dimension_argument(value, &context_style) {
                    style.padding.top = length;
                }
            }
            "bottom" | "innerbottommargin" => {
                if let Some(length) = self.parse_dimension_argument(value, &context_style) {
                    style.padding.bottom = length;
                }
            }
            _ => {}
        }
    }

    fn emit_display_math(&mut self, source: &str) {
        if source.is_empty() {
            return;
        }
        let mut style = self.paragraph_style();
        style.align = Align::Center;
        style.space_before = Twips::from_pt(6.0);
        style.space_after = Twips::from_pt(6.0);
        let mut paragraph = Paragraph::new(style);
        paragraph.runs.push(Inline::Math(MathRun {
            source: source.to_owned(),
            display: true,
            style: self.options.body.clone(),
        }));
        self.push_block(Block::Paragraph(paragraph));
    }

    fn emit_equation_environment(&mut self, content: &str, environment: &str) {
        let starred = environment.ends_with('*');
        let base = environment.trim_end_matches('*');
        let output_base = if base == "eqnarray" { "align" } else { base };
        let (clean, labels) = extract_labels(content);
        let clean = clean.trim();
        let mut last_number = None;
        let source = if base == "equation" {
            let suppressed = clean.contains("\\notag") || clean.contains("\\nonumber");
            let explicit_tag = clean.contains("\\tag");
            if !starred && !suppressed && !explicit_tag {
                self.equation_count += 1;
                let number = self.equation_count.to_string();
                last_number = Some(number.clone());
                format!("\\begin{{equation*}}{clean}\\tag{{{number}}}\\end{{equation*}}")
            } else {
                format!("\\begin{{equation*}}{clean}\\end{{equation*}}")
            }
        } else {
            let mut rows = Vec::new();
            for row in split_math_rows(clean) {
                let row = row.trim();
                let row = if base == "eqnarray" {
                    normalize_eqnarray_row(row)
                } else {
                    row.to_owned()
                };
                let suppressed =
                    row.contains("\\notag") || row.contains("\\nonumber") || row.contains("\\tag");
                if !starred && !suppressed {
                    self.equation_count += 1;
                    let number = self.equation_count.to_string();
                    last_number = Some(number.clone());
                    rows.push(format!("{row}\\tag{{{number}}}"));
                } else {
                    rows.push(row);
                }
            }
            format!(
                "\\begin{{{output_base}*}}{}\\end{{{output_base}*}}",
                rows.join("\\\\")
            )
        };
        self.last_label_target = last_number;
        self.register_labels(&labels);
        self.emit_display_math(&source);
    }

    fn emit_heading(&mut self, level: u8, title: &str, number: Option<&str>, in_outline: bool) {
        let size = heading_size_pt(level, self.options.body.size.to_pt(), self.uses_chapters);
        let family = match self.heading_family {
            HeadingFamily::Body => self.options.body.family.clone(),
            HeadingFamily::Sans => self
                .sans_family
                .clone()
                .map(text_font_family)
                .unwrap_or_else(|| text_font_family("Arial")),
            HeadingFamily::Mono => self.options.code.family.clone(),
        };
        let mut style = TextStyle {
            size: Twips::from_pt(size),
            family,
            bold: self.heading_bold,
            italic: self.heading_italic,
            ..self.options.body.clone()
        };
        let mut small_caps = false;
        let mut alignment = self.heading_alignment;
        if let Some(command) = heading_command_for_level(level, self.uses_chapters)
            && let Some(index) = heading_command_index(command)
        {
            let codes = self.heading_formats[index].clone();
            for code in codes {
                let expanded = expand_macros(&code, &self.macros).0;
                self.apply_heading_style_code(
                    &expanded,
                    &mut style,
                    &mut small_caps,
                    &mut alignment,
                );
            }
        }
        let display_title = match number {
            Some(number) => format!("{number} {title}"),
            None => title.to_owned(),
        };
        let mut paragraph = Paragraph::new(self.paragraph_style());
        if let Some(alignment) = alignment {
            paragraph.style.align = alignment;
        }
        paragraph.heading_level = in_outline.then_some(level);
        paragraph.style.keep_with_next = !self.is_beamer;
        paragraph.style.line_spacing = LineSpacing::MultipleEm(1.0);
        paragraph.style.space_before = Twips::from_pt(if level == 1 { 12.0 } else { 8.0 });
        paragraph.style.space_after = Twips::from_pt(4.0);
        self.last_label_target = number.map(str::to_owned);
        paragraph.runs = self.parse_inlines_styled(&display_title, &style, small_caps);
        if self.document.metadata.title.is_none() {
            self.document.metadata.title = Some(plain_text(&paragraph.runs));
        }
        self.push_block(Block::Paragraph(paragraph));
    }

    fn parse_caption_line(&mut self, content: &str) {
        let chars: Vec<char> = content.chars().collect();
        let mut position = 0usize;
        if chars.first() == Some(&'*') {
            position = 1;
        }
        let _ = take_optional(&chars, &mut position);
        if let Some(text) = take_argument(&chars, &mut position) {
            self.emit_caption(&text);
            let trailing: String = chars[position..].iter().collect();
            if !trailing.trim().is_empty() {
                let _ = self.parse_inlines(&trailing, &self.options.body.clone());
            }
        }
    }

    fn parse_caption_of_line(&mut self, content: &str) {
        let chars: Vec<char> = content.chars().collect();
        let mut position = 0usize;
        let Some(kind) = take_argument(&chars, &mut position) else {
            return;
        };
        let kind = match kind.trim() {
            "figure" => CaptionKind::Figure,
            "table" => CaptionKind::Table,
            other => {
                self.warn(
                    DiagnosticCode::Unsupported,
                    format!("unsupported captionof type: {other}"),
                );
                return;
            }
        };
        let _ = take_optional(&chars, &mut position);
        let Some(text) = take_argument(&chars, &mut position) else {
            return;
        };
        let previous = self.caption_kind.replace(kind);
        self.emit_caption(&text);
        let trailing: String = chars[position..].iter().collect();
        if !trailing.trim().is_empty() {
            let _ = self.parse_inlines(&trailing, &self.options.body.clone());
        }
        self.caption_kind = previous;
    }

    fn emit_caption(&mut self, text: &str) {
        let mut style = self.paragraph_style();
        style.align = Align::Center;
        style.space_after = Twips::from_pt(8.0);
        let mut paragraph = Paragraph::new(style);
        let caption_style = TextStyle {
            size: Twips::from_pt((self.options.body.size.to_pt() - 1.0).max(1.0)),
            ..self.options.body.clone()
        };
        let (prefix, label_target) = match self.caption_kind {
            Some(CaptionKind::Figure) => {
                self.figure_count += 1;
                (
                    format!("Figure {}: ", self.figure_count),
                    Some(self.figure_count.to_string()),
                )
            }
            Some(CaptionKind::Table) => {
                self.table_count += 1;
                (
                    format!("Table {}: ", self.table_count),
                    Some(self.table_count.to_string()),
                )
            }
            Some(CaptionKind::SubFigure) => {
                self.subfigure_count += 1;
                let letter = format_alpha(self.subfigure_count as usize, false);
                (
                    format!("({letter}) "),
                    Some(format!("{}{letter}", self.figure_count + 1)),
                )
            }
            None => (String::new(), None),
        };
        self.last_label_target = label_target;
        if !prefix.is_empty() {
            paragraph
                .runs
                .push(Inline::Text(TextRun::new(prefix, caption_style.clone())));
        }
        paragraph
            .runs
            .extend(self.parse_inlines(text, &caption_style));
        self.push_block(Block::Paragraph(paragraph));
    }

    fn emit_title(&mut self) {
        let body_size = self.options.body.size.to_pt();
        if let Some(title) = self.title.clone() {
            let style = TextStyle {
                size: Twips::from_pt(if self.is_beamer {
                    24.0
                } else {
                    title_size_pt(body_size)
                }),
                bold: self.is_beamer,
                ..self.options.body.clone()
            };
            let mut style_paragraph = self.paragraph_style();
            style_paragraph.align = Align::Center;
            style_paragraph.line_spacing = LineSpacing::MultipleEm(1.0);
            style_paragraph.space_after = Twips::from_pt(8.0);
            let mut paragraph = Paragraph::new(style_paragraph);
            paragraph.runs = self.parse_inlines(&title, &style);
            if self.document.metadata.title.is_none() {
                self.document.metadata.title = Some(plain_text(&paragraph.runs));
            }
            self.push_block(Block::Paragraph(paragraph));
        }
        let detail_style = TextStyle {
            size: Twips::from_pt(if self.is_beamer {
                body_size
            } else {
                title_detail_size_pt(body_size)
            }),
            ..self.options.body.clone()
        };
        if let Some(author) = self.author.clone() {
            let mut style_paragraph = self.paragraph_style();
            style_paragraph.align = Align::Center;
            style_paragraph.line_spacing = LineSpacing::MultipleEm(1.0);
            style_paragraph.space_after = Twips::from_pt(4.0);
            let mut paragraph = Paragraph::new(style_paragraph);
            paragraph
                .runs
                .extend(self.parse_inlines(&author, &detail_style));
            self.push_block(Block::Paragraph(paragraph));
        }
        if let Some(date) = self.date.clone() {
            let mut style_paragraph = self.paragraph_style();
            style_paragraph.align = Align::Center;
            style_paragraph.line_spacing = LineSpacing::MultipleEm(1.0);
            style_paragraph.space_after = Twips::from_pt(12.0);
            let mut paragraph = Paragraph::new(style_paragraph);
            paragraph
                .runs
                .extend(self.parse_inlines(&date, &detail_style));
            self.push_block(Block::Paragraph(paragraph));
        }
    }

    fn flush_paragraph(&mut self, paragraph: &mut String) {
        let text = paragraph.trim().to_owned();
        paragraph.clear();
        if text.is_empty() {
            return;
        }
        let runs = self.parse_inlines(&text, &self.options.body.clone());
        if runs.is_empty() {
            return;
        }
        if runs.len() == 1
            && let Inline::Image(image) = &runs[0]
        {
            let mut block = ImageBlock::new(image.image);
            block.size = image.size;
            block.align = self.alignment_override.unwrap_or(Align::Center);
            block.alt = image.alt.clone();
            self.push_block(Block::Image(block));
            return;
        }
        if runs
            .iter()
            .any(|inline| matches!(inline, Inline::Math(math) if math.display))
        {
            let mut segment = Vec::new();
            for run in runs {
                if matches!(&run, Inline::Math(math) if math.display) {
                    self.push_paragraph_runs(std::mem::take(&mut segment));
                    self.push_display_math_block(run);
                } else {
                    segment.push(run);
                }
            }
            self.push_paragraph_runs(segment);
            return;
        }
        self.push_paragraph_runs(runs);
    }

    fn push_paragraph_runs(&mut self, mut runs: Vec<Inline>) {
        trim_inlines(&mut runs);
        if runs.is_empty() {
            return;
        }
        let mut style = self.paragraph_style();
        style.space_after = self.paragraph_skip;
        if !self.suppress_next_indent {
            style.first_line_indent = self.paragraph_indent;
        }
        let mut paragraph = Paragraph::new(style);
        paragraph.runs = runs;
        self.push_block(Block::Paragraph(paragraph));
        self.suppress_next_indent = false;
    }

    fn push_display_math_block(&mut self, math: Inline) {
        let mut style = self.paragraph_style();
        style.align = Align::Center;
        style.space_before = Twips::from_pt(6.0);
        style.space_after = Twips::from_pt(6.0);
        let mut paragraph = Paragraph::new(style);
        paragraph.runs.push(math);
        self.push_block(Block::Paragraph(paragraph));
    }

    fn paragraph_style(&self) -> ParaStyle {
        ParaStyle {
            align: self.alignment_override.unwrap_or_default(),
            line_spacing: LineSpacing::Exact(Twips::from_pt(body_baseline_skip_pt(
                self.options.body.size.to_pt(),
            ))),
            space_after: Twips::from_pt(6.0),
            ..ParaStyle::default()
        }
    }

    fn parse_inlines(&mut self, text: &str, style: &TextStyle) -> Vec<Inline> {
        self.parse_inlines_styled(text, style, false)
    }

    fn parse_inlines_styled(
        &mut self,
        text: &str,
        style: &TextStyle,
        small_caps: bool,
    ) -> Vec<Inline> {
        let chars: Vec<char> = text.chars().collect();
        let mut runs = self.parse_inline_chars_styled(&chars, style, small_caps);
        trim_inlines(&mut runs);
        runs
    }

    fn mark_text(&mut self, text: &str) -> String {
        let style = self.options.body.clone();
        plain_text(&self.parse_inlines(text, &style))
            .trim()
            .to_owned()
    }

    fn resolve_color(&self, specification: &str, model: Option<&str>) -> Option<Rgba> {
        match model {
            Some(model) => parse_color_model(model, specification),
            None => resolve_color_expression(&self.colors, specification),
        }
    }

    fn take_leading_color_command(&mut self, text: &str, command: &str) -> (Option<Rgba>, String) {
        let Some((specification, model, rest)) = strip_color_command(text, command) else {
            return (None, text.to_owned());
        };
        match self.resolve_color(&specification, model.as_deref()) {
            Some(color) => (Some(color), rest),
            None => {
                self.warn(
                    DiagnosticCode::Unsupported,
                    format!("unsupported LaTeX color: {specification}"),
                );
                (None, rest)
            }
        }
    }

    fn parse_dimension_argument(&self, specification: &str, style: &TextStyle) -> Option<Twips> {
        let expanded = expand_macros(specification, &self.macros).0;
        let specification = expanded.trim();
        let context = self.image_context(style);
        if let Some(length) = parse_length(specification, &context) {
            return Some(length);
        }
        let value = specification.parse::<f64>().ok()?;
        (value.is_finite() && value > 0.0).then(|| Twips::from_pt(value))
    }

    fn apply_usefont(
        &self,
        family: &str,
        series: &str,
        shape: &str,
        style: &mut TextStyle,
        small_caps: &mut bool,
    ) {
        let family = family.trim();
        if !family.is_empty() {
            let family = family.to_ascii_lowercase();
            style.family = if family.contains("ss")
                || matches!(family.as_str(), "phv" | "qhv" | "pag" | "qag")
            {
                self.sans_family
                    .clone()
                    .map(text_font_family)
                    .unwrap_or_else(|| text_font_family("Arial"))
            } else if family.contains("tt")
                || matches!(family.as_str(), "pcr" | "cmtt" | "lmtt" | "qcr")
            {
                self.options.code.family.clone()
            } else {
                self.options.body.family.clone()
            };
        }
        let series = series.trim().to_ascii_lowercase();
        if !series.is_empty() {
            if series.starts_with('b') || matches!(series.as_str(), "sb" | "db" | "ub") {
                style.bold = true;
            } else if series.starts_with('m') || series.starts_with('l') || series == "r" {
                style.bold = false;
            }
        }
        let shape = shape.trim().to_ascii_lowercase();
        if !shape.is_empty() {
            if shape.starts_with("it") || shape.starts_with("sl") {
                style.italic = true;
                *small_caps = false;
            } else if shape.starts_with("sc") {
                style.italic = false;
                *small_caps = true;
            } else if matches!(shape.as_str(), "n" | "up" | "rm") {
                style.italic = false;
                *small_caps = false;
            }
        }
    }

    fn apply_heading_style_code(
        &self,
        code: &str,
        style: &mut TextStyle,
        small_caps: &mut bool,
        alignment: &mut Option<Align>,
    ) {
        let chars: Vec<char> = code.chars().collect();
        let mut position = 0usize;
        while position < chars.len() {
            if chars[position] != '\\' {
                position += 1;
                continue;
            }
            position += 1;
            let command = parse_command_name(&chars, &mut position);
            match command.as_str() {
                "color" => {
                    let model = take_optional(&chars, &mut position);
                    if let Some(specification) = take_argument(&chars, &mut position)
                        && let Some(color) = self.resolve_color(&specification, model.as_deref())
                    {
                        style.color = color;
                    }
                }
                "normalcolor" => {
                    style.color = self.options.body.color.clone();
                }
                "fontsize" => {
                    let size = take_argument(&chars, &mut position);
                    let _baseline_skip = take_argument(&chars, &mut position);
                    if let Some(size) = size
                        && let Some(size) = self.parse_dimension_argument(&size, style)
                    {
                        style.size = size;
                    }
                }
                "selectfont" => {}
                "usefont" => {
                    let _encoding = take_argument(&chars, &mut position);
                    let family = take_argument(&chars, &mut position);
                    let series = take_argument(&chars, &mut position);
                    let shape = take_argument(&chars, &mut position);
                    if let (Some(family), Some(series), Some(shape)) = (family, series, shape) {
                        self.apply_usefont(&family, &series, &shape, style, small_caps);
                    }
                }
                "bf" | "bfseries" => style.bold = true,
                "md" | "mdseries" => style.bold = false,
                "it" | "itshape" | "sl" | "slshape" => {
                    style.italic = true;
                    *small_caps = false;
                }
                "sc" | "scshape" => {
                    style.italic = false;
                    *small_caps = true;
                }
                "up" | "upshape" => {
                    style.italic = false;
                    *small_caps = false;
                }
                "em" => {
                    style.italic = !style.italic;
                    *small_caps = false;
                }
                "rm" | "rmfamily" => {
                    style.family = self.options.body.family.clone();
                }
                "sf" | "sffamily" => {
                    style.family = self
                        .sans_family
                        .clone()
                        .map(text_font_family)
                        .unwrap_or_else(|| text_font_family("Arial"));
                }
                "tt" | "ttfamily" => {
                    style.family = self.options.code.family.clone();
                }
                "tiny" | "scriptsize" | "footnotesize" | "small" | "normalsize" | "large"
                | "Large" | "LARGE" | "huge" | "Huge" => {
                    if let Some(size) =
                        font_size_command_pt(&command, self.options.body.size.to_pt())
                    {
                        style.size = Twips::from_pt(size);
                    }
                }
                "normalfont" => {
                    style.family = self.options.body.family.clone();
                    style.bold = false;
                    style.italic = false;
                    *small_caps = false;
                }
                "centering" => *alignment = Some(Align::Center),
                "raggedright" => *alignment = Some(Align::Left),
                "raggedleft" => *alignment = Some(Align::Right),
                _ => {}
            }
        }
    }

    fn parse_inline_chars(&mut self, chars: &[char], style: &TextStyle) -> Vec<Inline> {
        self.parse_inline_chars_styled(chars, style, false)
    }

    fn parse_inline_chars_styled(
        &mut self,
        chars: &[char],
        style: &TextStyle,
        small_caps: bool,
    ) -> Vec<Inline> {
        let mut current_style = style.clone();
        let mut current_small_caps = small_caps;
        let mut runs = Vec::new();
        let mut buffer = String::new();
        let mut index = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            match ch {
                '\\' => {
                    index += 1;
                    let command = parse_command_name(chars, &mut index);
                    if command.is_empty() {
                        buffer.push('\\');
                        continue;
                    }
                    match command.as_str() {
                        "\\" => {
                            if chars.get(index) == Some(&'*') {
                                index += 1;
                            }
                            let _ = take_optional(chars, &mut index);
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            runs.push(Inline::Text(TextRun::new("\n", current_style.clone())));
                        }
                        "(" | "[" => {
                            let close = if command == "(" { "\\)" } else { "\\]" };
                            if let Some((source, next)) = take_until_sequence(chars, index, close) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                runs.push(Inline::Math(MathRun {
                                    source: source.trim().to_owned(),
                                    display: command == "[",
                                    style: current_style.clone(),
                                }));
                                index = next;
                            } else {
                                self.warn(
                                    DiagnosticCode::Other,
                                    "unclosed math delimiter; kept as text",
                                );
                                buffer.push('\\');
                                buffer.push_str(&command);
                            }
                        }
                        "color" => {
                            let model = take_optional(chars, &mut index);
                            let Some(specification) = take_argument(chars, &mut index) else {
                                self.warn(
                                    DiagnosticCode::Unsupported,
                                    "malformed LaTeX color declaration",
                                );
                                continue;
                            };
                            match self.resolve_color(&specification, model.as_deref()) {
                                Some(color) => current_style.color = color,
                                None => self.warn(
                                    DiagnosticCode::Unsupported,
                                    format!("unsupported LaTeX color: {specification}"),
                                ),
                            }
                        }
                        "hypersetup" => {
                            if let Some(options) = take_argument(chars, &mut index) {
                                self.apply_hypersetup(&options);
                            }
                        }
                        "textcolor" => {
                            let model = take_optional(chars, &mut index);
                            let Some(specification) = take_argument(chars, &mut index) else {
                                self.warn(
                                    DiagnosticCode::Unsupported,
                                    "malformed LaTeX color command",
                                );
                                continue;
                            };
                            match self.resolve_color(&specification, model.as_deref()) {
                                Some(color) => {
                                    self.parse_styled_argument(
                                        chars,
                                        &mut index,
                                        &current_style,
                                        &mut runs,
                                        &mut buffer,
                                        current_small_caps,
                                        |style| style.color = color,
                                    );
                                }
                                None => {
                                    self.warn(
                                        DiagnosticCode::Unsupported,
                                        format!("unsupported LaTeX color: {specification}"),
                                    );
                                    if let Some(text) = take_argument(chars, &mut index) {
                                        flush_text(
                                            &mut runs,
                                            &mut buffer,
                                            &current_style,
                                            current_small_caps,
                                        );
                                        let inner_chars: Vec<char> = text.chars().collect();
                                        runs.extend(self.parse_inline_chars_styled(
                                            &inner_chars,
                                            &current_style,
                                            current_small_caps,
                                        ));
                                    }
                                }
                            }
                        }
                        "bf" | "bfseries" => current_style.bold = true,
                        "md" | "mdseries" => current_style.bold = false,
                        "it" | "itshape" | "sl" | "slshape" => {
                            current_style.italic = true;
                            current_small_caps = false;
                        }
                        "sc" | "scshape" => {
                            current_small_caps = true;
                            current_style.italic = false;
                        }
                        "up" | "upshape" => {
                            current_style.italic = false;
                            current_small_caps = false;
                        }
                        "em" => {
                            current_style.italic = !current_style.italic;
                            current_small_caps = false;
                        }
                        "rm" | "rmfamily" => {
                            current_style.family = self.options.body.family.clone();
                        }
                        "sf" | "sffamily" => {
                            current_style.family = self
                                .sans_family
                                .clone()
                                .map(text_font_family)
                                .unwrap_or_else(|| self.options.body.family.clone());
                        }
                        "tt" | "ttfamily" => {
                            current_style.family = self.options.code.family.clone();
                        }
                        "tiny" | "scriptsize" | "footnotesize" | "small" | "normalsize"
                        | "large" | "Large" | "LARGE" | "huge" | "Huge" => {
                            if let Some(size) =
                                font_size_command_pt(&command, self.options.body.size.to_pt())
                            {
                                current_style.size = Twips::from_pt(size);
                            }
                        }
                        "normalfont" => {
                            current_style.family = self.options.body.family.clone();
                            current_style.bold = false;
                            current_style.italic = false;
                            current_small_caps = false;
                        }
                        "fontsize" => {
                            let size = take_argument(chars, &mut index);
                            let _baseline_skip = take_argument(chars, &mut index);
                            if let Some(size) = size
                                && let Some(size) =
                                    self.parse_dimension_argument(&size, &current_style)
                            {
                                current_style.size = size;
                            }
                        }
                        "selectfont" => {}
                        "usefont" => {
                            let _encoding = take_argument(chars, &mut index);
                            let family = take_argument(chars, &mut index);
                            let series = take_argument(chars, &mut index);
                            let shape = take_argument(chars, &mut index);
                            if let (Some(family), Some(series), Some(shape)) =
                                (family, series, shape)
                            {
                                self.apply_usefont(
                                    &family,
                                    &series,
                                    &shape,
                                    &mut current_style,
                                    &mut current_small_caps,
                                );
                            }
                        }
                        "textsc" => {
                            if let Some(argument) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let mut inner_style = current_style.clone();
                                inner_style.italic = false;
                                let inner_chars: Vec<char> = argument.chars().collect();
                                runs.extend(self.parse_inline_chars_styled(
                                    &inner_chars,
                                    &inner_style,
                                    true,
                                ));
                            }
                        }
                        "textbf" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.bold = true;
                                },
                            );
                        }
                        "textit" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.italic = true;
                                },
                            );
                        }
                        "emph" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.italic = !s.italic;
                                },
                            );
                        }
                        "texttt" => {
                            let family = self.options.code.family.clone();
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.family = family.clone();
                                },
                            );
                        }
                        "textrm" => {
                            let family = self.options.body.family.clone();
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.family = family.clone();
                                },
                            );
                        }
                        "textsf" => {
                            let family = self
                                .sans_family
                                .clone()
                                .map(text_font_family)
                                .unwrap_or_else(|| self.options.body.family.clone());
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.family = family.clone();
                                },
                            );
                        }
                        "textnormal" | "mbox" | "text" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "makebox" | "framebox" => {
                            let _ = take_optional(chars, &mut index);
                            let _ = take_optional(chars, &mut index);
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "raisebox" => {
                            let _ = take_argument(chars, &mut index);
                            let _ = take_optional(chars, &mut index);
                            let _ = take_optional(chars, &mut index);
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "parbox" => {
                            let _ = take_optional(chars, &mut index);
                            let _ = take_optional(chars, &mut index);
                            let _ = take_optional(chars, &mut index);
                            let _ = take_argument(chars, &mut index);
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "fbox" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "colorbox" => {
                            let _ = take_optional(chars, &mut index);
                            let _ = take_argument(chars, &mut index);
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "fcolorbox" => {
                            let _ = take_optional(chars, &mut index);
                            let _ = take_argument(chars, &mut index);
                            let _ = take_argument(chars, &mut index);
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |_| {},
                            );
                        }
                        "underline" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.underline = true;
                                },
                            );
                        }
                        "textsuperscript" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.superscript = true;
                                },
                            );
                        }
                        "textsubscript" => {
                            self.parse_styled_argument(
                                chars,
                                &mut index,
                                &current_style,
                                &mut runs,
                                &mut buffer,
                                current_small_caps,
                                |s| {
                                    s.subscript = true;
                                },
                            );
                        }
                        "url" => {
                            if let Some(url) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let link_style = self.external_link_style(&current_style);
                                runs.push(Inline::Link(Link::new(
                                    LinkTarget::Uri(url.clone()),
                                    vec![Inline::Text(TextRun::new(url, link_style))],
                                )));
                            }
                        }
                        "href" => {
                            let url = take_argument(chars, &mut index);
                            let text = take_argument(chars, &mut index);
                            if let (Some(url), Some(text)) = (url, text) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let link_style = self.external_link_style(&current_style);
                                let chars: Vec<char> = text.chars().collect();
                                let inner = self.parse_inline_chars_styled(
                                    &chars,
                                    &link_style,
                                    current_small_caps,
                                );
                                runs.push(Inline::Link(Link::new(LinkTarget::Uri(url), inner)));
                            }
                        }
                        "includegraphics" => {
                            if chars.get(index) == Some(&'*') {
                                index += 1;
                            }
                            let options = take_optional(chars, &mut index);
                            if let Some(path) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                if let Some(image) =
                                    self.load_image(&path, options.as_deref(), &current_style)
                                {
                                    runs.push(image);
                                }
                            }
                        }
                        "footnote" => {
                            if let Some(text) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                if let Some(note) = self.push_footnote(&text) {
                                    runs.push(Inline::Note(note));
                                }
                            }
                        }
                        "newline" | "linebreak" | "par" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            runs.push(Inline::Text(TextRun::new("\n", current_style.clone())));
                        }
                        " " | "," | ";" | ":" | "!" | "quad" | "qquad" | "enspace"
                        | "thinspace" => {
                            buffer.push(' ');
                        }
                        "%" | "$" | "&" | "#" | "_" | "{" | "}" => {
                            buffer.push(command.chars().next().unwrap())
                        }
                        "markboth" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            let left = take_argument(chars, &mut index)
                                .map(|text| self.mark_text(&text))
                                .filter(|text| !text.is_empty());
                            let right = take_argument(chars, &mut index)
                                .map(|text| self.mark_text(&text))
                                .filter(|text| !text.is_empty());
                            runs.push(Inline::Mark(PageMark { left, right }));
                        }
                        "markright" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            let right = take_argument(chars, &mut index)
                                .map(|text| self.mark_text(&text))
                                .filter(|text| !text.is_empty());
                            runs.push(Inline::Mark(PageMark { left: None, right }));
                        }
                        "markleft" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            let left = take_argument(chars, &mut index)
                                .map(|text| self.mark_text(&text))
                                .filter(|text| !text.is_empty());
                            runs.push(Inline::Mark(PageMark { left, right: None }));
                        }
                        "printbibliography" => {
                            while chars.get(index) == Some(&'[') {
                                let _ = take_optional(chars, &mut index);
                            }
                        }
                        "setlength" | "addtolength" => {
                            let _ = take_argument(chars, &mut index);
                            let _ = take_argument(chars, &mut index);
                        }
                        "bibliography" | "bibliographystyle" | "addbibresource" | "nocite" => {
                            while chars.get(index) == Some(&'[') {
                                let _ = take_optional(chars, &mut index);
                            }
                            let _ = take_argument(chars, &mut index);
                        }
                        "label" => {
                            if let Some(label) = take_argument(chars, &mut index) {
                                self.register_labels(&[label]);
                            }
                        }
                        "ref" | "eqref" => {
                            if let Some(label) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let resolved = self.labels.get(&label).cloned();
                                let text = match resolved {
                                    Some(value) if command == "eqref" => format!("({value})"),
                                    Some(value) => value,
                                    None => {
                                        self.unresolved_references = true;
                                        self.warn(
                                            DiagnosticCode::Unsupported,
                                            format!("unresolved LaTeX reference: {label}"),
                                        );
                                        "??".to_owned()
                                    }
                                };
                                runs.push(Inline::Text(TextRun::new(text, current_style.clone())));
                            }
                        }
                        "today" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            if let Some(date) = current_latex_date() {
                                runs.push(Inline::Text(TextRun::new(date, current_style.clone())));
                            } else {
                                self.warn(
                                    DiagnosticCode::Unsupported,
                                    "LaTeX \\today is unavailable on this target",
                                );
                            }
                        }
                        "pageref" => {
                            if let Some(label) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                self.unresolved_references = true;
                                self.warn(
                                    DiagnosticCode::Unsupported,
                                    format!("page references are not resolved: {label}"),
                                );
                                runs.push(Inline::Text(TextRun::new("??", current_style.clone())));
                            }
                        }
                        "thepage" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            runs.push(Inline::Field(Field::new(FieldKind::PageNumber)));
                        }
                        "leftmark" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            runs.push(Inline::Field(Field::new(FieldKind::LeftMark)));
                        }
                        "rightmark" => {
                            flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                            runs.push(Inline::Field(Field::new(FieldKind::RightMark)));
                        }
                        "fancyplain" => {
                            let _ = take_argument(chars, &mut index);
                            if let Some(fancy) = take_argument(chars, &mut index) {
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let inner_chars: Vec<char> = fancy.chars().collect();
                                runs.extend(self.parse_inline_chars_styled(
                                    &inner_chars,
                                    &current_style,
                                    current_small_caps,
                                ));
                            }
                        }
                        "cite" | "vspace" | "hspace" | "pagebreak" | "begin" | "end" | "item"
                        | "caption" => {
                            let _ = take_argument(chars, &mut index);
                            if command == "cite" {
                                self.warn(
                                    DiagnosticCode::Unsupported,
                                    format!("LaTeX {command} is not resolved yet"),
                                );
                            }
                        }
                        "noindent" | "centering" | "smallskip" | "medskip" | "bigskip"
                        | "hfill" | "vfill" | "columnbreak" | "hline" | "toprule" | "midrule"
                        | "bottomrule" => {}
                        _ => {
                            if let Some(combining) = accent_combining_mark(&command) {
                                self.parse_accented_argument(
                                    chars,
                                    &mut index,
                                    combining,
                                    &current_style,
                                    &mut runs,
                                    &mut buffer,
                                    current_small_caps,
                                );
                                continue;
                            }
                            if let Some(symbol) = latex_text_symbol(&command) {
                                buffer.push_str(symbol);
                                continue;
                            }
                            let mut lookahead = index;
                            skip_whitespace(chars, &mut lookahead);
                            if chars.get(lookahead) == Some(&'{')
                                && let Some(argument) = take_group(chars, &mut lookahead)
                            {
                                index = lookahead;
                                flush_text(
                                    &mut runs,
                                    &mut buffer,
                                    &current_style,
                                    current_small_caps,
                                );
                                let inner_chars: Vec<char> = argument.chars().collect();
                                runs.extend(self.parse_inline_chars_styled(
                                    &inner_chars,
                                    &current_style,
                                    current_small_caps,
                                ));
                            }
                            self.warn(
                                DiagnosticCode::Unsupported,
                                format!("unsupported LaTeX command: \\{command}"),
                            );
                        }
                    }
                }
                '$' => {
                    let double = chars.get(index + 1) == Some(&'$');
                    let closer = if double { "$$" } else { "$" };
                    if let Some((source, next)) =
                        take_until_sequence(chars, index + if double { 2 } else { 1 }, closer)
                    {
                        flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                        runs.push(Inline::Math(MathRun {
                            source: source.trim().to_owned(),
                            display: double,
                            style: current_style.clone(),
                        }));
                        index = next;
                    } else {
                        buffer.push_str(closer);
                        index += if double { 2 } else { 1 };
                    }
                }
                '{' => {
                    let mut position = index;
                    if let Some(inner) = take_group(chars, &mut position) {
                        let inner_chars: Vec<char> = inner.chars().collect();
                        flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
                        runs.extend(self.parse_inline_chars_styled(
                            &inner_chars,
                            &current_style,
                            current_small_caps,
                        ));
                        index = position;
                    } else {
                        buffer.push('{');
                        index += 1;
                    }
                }
                '}' => index += 1,
                '~' => {
                    buffer.push('\u{00A0}');
                    index += 1;
                }
                ch if ch.is_whitespace() => {
                    if buffer.is_empty() {
                        let after_line_break = matches!(
                            runs.last(),
                            Some(Inline::Text(run)) if run.text.ends_with('\n')
                        );
                        if !runs.is_empty() && !after_line_break {
                            buffer.push(' ');
                        }
                    } else if !buffer.ends_with(' ') {
                        buffer.push(' ');
                    }
                    index += 1;
                }
                _ => {
                    buffer.push(ch);
                    index += 1;
                }
            }
        }
        flush_text(&mut runs, &mut buffer, &current_style, current_small_caps);
        runs
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_accented_argument(
        &mut self,
        chars: &[char],
        index: &mut usize,
        combining: char,
        style: &TextStyle,
        runs: &mut Vec<Inline>,
        buffer: &mut String,
        small_caps: bool,
    ) {
        let Some(argument) = take_argument(chars, index) else {
            return;
        };
        let argument = replace_latex_command(&argument, "i", "i");
        let argument = replace_latex_command(&argument, "j", "j");
        let inner_chars: Vec<char> = argument.chars().collect();
        let mut inner_runs = self.parse_inline_chars_styled(&inner_chars, style, small_caps);
        if let Some(run) = inner_runs.iter_mut().find_map(|inline| match inline {
            Inline::Text(run) => Some(run),
            _ => None,
        }) && let Some(first) = run.text.chars().next()
        {
            let rest = run.text.chars().skip(1).collect::<String>();
            run.text = format!("{first}{combining}{rest}").nfc().collect();
        }
        flush_text(runs, buffer, style, small_caps);
        runs.extend(inner_runs);
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_styled_argument(
        &mut self,
        chars: &[char],
        index: &mut usize,
        style: &TextStyle,
        runs: &mut Vec<Inline>,
        buffer: &mut String,
        small_caps: bool,
        apply: impl FnOnce(&mut TextStyle),
    ) {
        let Some(argument) = take_argument(chars, index) else {
            return;
        };
        let mut inner_style = style.clone();
        apply(&mut inner_style);
        let inner_chars: Vec<char> = argument.chars().collect();
        flush_text(runs, buffer, style, small_caps);
        runs.extend(self.parse_inline_chars_styled(&inner_chars, &inner_style, small_caps));
    }

    fn push_footnote(&mut self, text: &str) -> Option<NoteRef> {
        if self.footnote_depth > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                "nested footnotes are not supported",
            );
            return None;
        }
        self.footnote_depth += 1;
        let chars: Vec<char> = text.chars().collect();
        let runs = self.parse_inline_chars(&chars, &self.options.body.clone());
        self.footnote_depth -= 1;
        let id = self.next_note;
        self.next_note += 1;
        let mut style = self.paragraph_style();
        style.space_after = Twips::ZERO;
        let mut paragraph = Paragraph::new(style);
        paragraph.runs = runs;
        self.document.notes.push(Note::new(
            NoteKind::Footnote,
            id,
            vec![Block::Paragraph(paragraph)],
        ));
        Some(NoteRef::new(NoteKind::Footnote, id))
    }

    fn load_image(
        &mut self,
        path: &str,
        options: Option<&str>,
        style: &TextStyle,
    ) -> Option<Inline> {
        let src = path.trim();
        if src.is_empty() {
            self.warn(DiagnosticCode::Image, "image path is empty");
            return None;
        }
        if src.starts_with("http://") || src.starts_with("https://") || src.starts_with("data:") {
            self.warn(
                DiagnosticCode::Image,
                format!("remote image is not fetched: {src}"),
            );
            return Some(self.missing_image(src, style));
        }
        let Some(path) = self.resolve_image_path(src) else {
            self.warn(DiagnosticCode::Image, format!("image not found: {src}"));
            return Some(self.missing_image(src, style));
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.warn(
                    DiagnosticCode::Image,
                    format!("image could not be read {}: {error}", path.display()),
                );
                return Some(self.missing_image(src, style));
            }
        };
        let page = match parse_image_page(options) {
            Ok(page) => page,
            Err(message) => {
                self.warn(DiagnosticCode::Image, message);
                return Some(self.missing_image(src, style));
            }
        };
        let is_pdf = bytes.starts_with(b"%PDF-");
        let (format, bytes, pixel_width, pixel_height) = if is_pdf {
            #[cfg(feature = "pdf-images")]
            {
                let page = page.unwrap_or(0);
                let (png, width, height) = match render_pdf_image(bytes, page) {
                    Ok(rendered) => rendered,
                    Err(message) => {
                        self.warn(
                            DiagnosticCode::Image,
                            format!(
                                "PDF image could not be rendered {}: {message}",
                                path.display()
                            ),
                        );
                        return Some(self.missing_image(src, style));
                    }
                };
                (ofdbox_folio_ir::ImageFormat::Png, png, width, height)
            }
            #[cfg(not(feature = "pdf-images"))]
            {
                let _ = page;
                self.warn(
                    DiagnosticCode::Image,
                    format!(
                        "PDF images are not supported in this build: {}",
                        path.display()
                    ),
                );
                return Some(self.missing_image(src, style));
            }
        } else {
            if page.is_some() {
                self.warn(
                    DiagnosticCode::Image,
                    format!(
                        "image option page is only supported for PDF images: {}",
                        path.display()
                    ),
                );
            }
            let Some(format) = detect_image_format(&bytes) else {
                self.warn(
                    DiagnosticCode::Image,
                    format!("unsupported image format: {}", path.display()),
                );
                return Some(self.missing_image(src, style));
            };
            let Some((pixel_width, pixel_height)) = image_dimensions(&bytes) else {
                self.warn(
                    DiagnosticCode::Image,
                    format!("image dimensions are unknown: {}", path.display()),
                );
                return Some(self.missing_image(src, style));
            };
            (format, bytes, pixel_width, pixel_height)
        };
        let context = self.image_context(style);
        let (transform, transform_warnings) = parse_image_transform(options, &context);
        for warning in transform_warnings {
            self.warn(DiagnosticCode::Image, warning);
        }
        let (format, bytes, pixel_width, pixel_height) = if transform.is_empty() {
            (format, bytes, pixel_width, pixel_height)
        } else {
            #[cfg(feature = "image-options")]
            match apply_image_transform(&bytes, transform) {
                Ok((bytes, width, height)) => {
                    (ofdbox_folio_ir::ImageFormat::Png, bytes, width, height)
                }
                Err(message) => {
                    self.warn(
                        DiagnosticCode::Image,
                        format!("image transform could not be applied: {message}"),
                    );
                    (format, bytes, pixel_width, pixel_height)
                }
            }
            #[cfg(not(feature = "image-options"))]
            {
                self.warn(
                    DiagnosticCode::Image,
                    "image transform options require the image-options feature",
                );
                (format, bytes, pixel_width, pixel_height)
            }
        };
        let asset = ImageAsset::new(
            format,
            Arc::from(bytes.as_slice()),
            pixel_width,
            pixel_height,
        );
        let id = self.document.resources.add_image(asset);
        let (size, warnings) = parse_image_size(options, pixel_width, pixel_height, &context);
        for warning in warnings {
            self.warn(DiagnosticCode::Image, warning);
        }
        Some(Inline::Image(InlineImage {
            image: id,
            size,
            alt: None,
        }))
    }

    fn missing_image(&self, src: &str, style: &TextStyle) -> Inline {
        let style = TextStyle {
            italic: true,
            ..style.clone()
        };
        Inline::Text(TextRun::new(format!("[image unavailable: {src}]"), style))
    }

    fn image_context(&self, style: &TextStyle) -> ImageContext {
        let setup = self.options.page_setup;
        let mut text_width = (setup.width.0 - setup.margins.left.0 - setup.margins.right.0).max(0);
        let columns = i64::from(setup.columns.max(1));
        let total_gap = setup.column_gap.0 * (columns - 1);
        let mut column_width = ((text_width - total_gap).max(0) / columns).max(0);
        if let Some(width) = self.line_width_override {
            text_width = width.0;
            column_width = width.0;
        }
        let text_height = (setup.height.0 - setup.margins.top.0 - setup.margins.bottom.0).max(0);
        ImageContext {
            text_width: Twips(text_width),
            column_width: Twips(column_width),
            text_height: Twips(text_height),
            page_width: setup.width,
            page_height: setup.height,
            em: if style.size.0 > 0 {
                style.size
            } else {
                self.options.body.size
            },
        }
    }

    fn resolve_image_path(&self, src: &str) -> Option<PathBuf> {
        let base = self
            .options
            .base_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let source = Path::new(src);
        let mut roots = Vec::new();
        if source.is_absolute() {
            roots.push(PathBuf::new());
        } else {
            roots.push(base.clone());
            for directory in &self.graphics_paths {
                roots.push(if directory.is_absolute() {
                    directory.clone()
                } else {
                    base.join(directory)
                });
            }
        }
        let extensions = [
            "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "jp2", "j2k", "pdf", "eps", "svg",
        ];
        for root in roots {
            let candidate = if source.is_absolute() {
                source.to_path_buf()
            } else {
                root.join(source)
            };
            if candidate.is_file() {
                return Some(candidate);
            }
            if candidate.extension().is_none() {
                for extension in extensions {
                    let mut with_extension = candidate.clone();
                    with_extension.set_extension(extension);
                    if with_extension.is_file() {
                        return Some(with_extension);
                    }
                }
            }
        }
        None
    }

    fn warn(&mut self, code: DiagnosticCode, message: impl Into<String>) {
        self.document
            .report
            .push(Diagnostic::new(Severity::Warning, code, message));
    }
}

#[derive(Clone, Copy, Debug)]
struct ImageContext {
    text_width: Twips,
    column_width: Twips,
    text_height: Twips,
    page_width: Twips,
    page_height: Twips,
    em: Twips,
}

fn parse_image_page(options: Option<&str>) -> Result<Option<usize>, String> {
    let Some(options) = options else {
        return Ok(None);
    };
    let mut page = None;
    for option in split_image_options(options) {
        let (key, value) = match option.split_once('=') {
            Some((key, value)) => (key.trim(), Some(value.trim())),
            None => (option.trim(), None),
        };
        if !key.eq_ignore_ascii_case("page") {
            continue;
        }
        let Some(value) = value else {
            return Err("image option page requires a value".to_owned());
        };
        let number: usize = value
            .parse()
            .map_err(|_| format!("image option page is invalid: {value}"))?;
        if number == 0 {
            return Err("image option page must be at least 1".to_owned());
        }
        page = Some(number - 1);
    }
    Ok(page)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ImageTransform {
    angle: Option<i32>,
    crop: Option<ImageCrop>,
}

impl ImageTransform {
    fn is_empty(self) -> bool {
        self.angle.is_none() && self.crop.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ImageCrop {
    Trim {
        left: Twips,
        bottom: Twips,
        right: Twips,
        top: Twips,
    },
    Viewport {
        left: f64,
        bottom: f64,
        right: f64,
        top: f64,
    },
}

fn parse_image_transform(
    options: Option<&str>,
    context: &ImageContext,
) -> (ImageTransform, Vec<String>) {
    let mut transform = ImageTransform::default();
    let mut warnings = Vec::new();
    let Some(options) = options else {
        return (transform, warnings);
    };
    for part in split_image_options(options) {
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key.trim(), Some(value.trim())),
            None => (part.trim(), None),
        };
        match key.to_ascii_lowercase().as_str() {
            "angle" => {
                let parsed = value.and_then(|value| value.parse::<f64>().ok());
                match parsed {
                    Some(angle) if angle.is_finite() => {
                        let normalized = angle.rem_euclid(360.0).round() as i32;
                        if normalized.rem_euclid(90) == 0 {
                            transform.angle = Some(normalized);
                        } else {
                            warnings.push(format!(
                                "image option angle must be a multiple of 90 degrees: {}",
                                value.unwrap_or_default()
                            ));
                        }
                    }
                    _ => warnings.push(format!(
                        "image option angle is invalid: {}",
                        value.unwrap_or_default()
                    )),
                }
            }
            "trim" => match value.and_then(|value| parse_trim(value, context)) {
                Some((left, bottom, right, top)) => {
                    transform.crop = Some(ImageCrop::Trim {
                        left,
                        bottom,
                        right,
                        top,
                    });
                }
                None => warnings.push(format!(
                    "image option trim is invalid: {}",
                    value.unwrap_or_default()
                )),
            },
            "viewport" => match value.and_then(parse_viewport) {
                Some((left, bottom, right, top)) => {
                    transform.crop = Some(ImageCrop::Viewport {
                        left,
                        bottom,
                        right,
                        top,
                    });
                }
                None => warnings.push(format!(
                    "image option viewport is invalid: {}",
                    value.unwrap_or_default()
                )),
            },
            "clip" => match value.map(str::to_ascii_lowercase).as_deref() {
                None | Some("true") | Some("yes") | Some("false") | Some("no") => {}
                _ => warnings.push(format!(
                    "image option clip is invalid: {}",
                    value.unwrap_or_default()
                )),
            },
            _ => {}
        }
    }
    (transform, warnings)
}

fn strip_option_braces(value: &str) -> &str {
    let value = value.trim();
    value
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
        .unwrap_or(value)
        .trim()
}

fn parse_trim(value: &str, context: &ImageContext) -> Option<(Twips, Twips, Twips, Twips)> {
    let parts = strip_option_braces(value)
        .split_whitespace()
        .collect::<Vec<_>>();
    if parts.len() != 4 {
        return None;
    }
    let parse = |part: &str| {
        if part == "0" {
            Some(Twips::ZERO)
        } else {
            parse_length(part, context)
        }
    };
    Some((
        parse(parts[0])?,
        parse(parts[1])?,
        parse(parts[2])?,
        parse(parts[3])?,
    ))
}

fn parse_viewport(value: &str) -> Option<(f64, f64, f64, f64)> {
    let parts = strip_option_braces(value)
        .split_whitespace()
        .collect::<Vec<_>>();
    if parts.len() != 4 {
        return None;
    }
    let left = parts[0].parse().ok()?;
    let bottom = parts[1].parse().ok()?;
    let right = parts[2].parse().ok()?;
    let top = parts[3].parse().ok()?;
    Some((left, bottom, right, top))
}

#[cfg(feature = "image-options")]
fn pixel_rect(width: u32, height: u32, crop: ImageCrop) -> Option<(u32, u32, u32, u32)> {
    let (left, top, right, bottom) = match crop {
        ImageCrop::Trim {
            left,
            bottom,
            right,
            top,
        } => (
            left.0 as f64 / 15.0,
            top.0 as f64 / 15.0,
            width as f64 - right.0 as f64 / 15.0,
            height as f64 - bottom.0 as f64 / 15.0,
        ),
        ImageCrop::Viewport {
            left,
            bottom,
            right,
            top,
        } => {
            let scale = 96.0 / 72.0;
            (
                left * scale,
                height as f64 - top * scale,
                right * scale,
                height as f64 - bottom * scale,
            )
        }
    };
    let x0 = left.round().clamp(0.0, width as f64) as u32;
    let y0 = top.round().clamp(0.0, height as f64) as u32;
    let x1 = right.round().clamp(0.0, width as f64) as u32;
    let y1 = bottom.round().clamp(0.0, height as f64) as u32;
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}

#[cfg(any(feature = "pdf-images", feature = "image-options"))]
fn encode_rgba_png(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer
            .write_image_data(data)
            .map_err(|error| error.to_string())?;
    }
    Ok(png)
}

#[cfg(feature = "image-options")]
fn apply_image_transform(
    bytes: &[u8],
    transform: ImageTransform,
) -> Result<(Vec<u8>, u32, u32), String> {
    let mut image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    if let Some(crop) = transform.crop {
        let (x0, y0, x1, y1) = pixel_rect(image.width(), image.height(), crop)
            .ok_or_else(|| "image crop would produce an empty image".to_owned())?;
        image = image.crop_imm(x0, y0, x1 - x0, y1 - y0);
    }
    if let Some(angle) = transform.angle {
        image = match angle {
            90 => image.rotate270(),
            180 => image.rotate180(),
            270 => image.rotate90(),
            _ => image,
        };
    }
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let png = encode_rgba_png(rgba.as_raw(), width, height)?;
    Ok((png, width, height))
}

#[cfg(feature = "pdf-images")]
fn render_pdf_image(bytes: Vec<u8>, page: usize) -> Result<(Vec<u8>, u32, u32), String> {
    use ofdbox_folio_ir::{DocumentSource, FontError, FontProvider, FontRequest};
    use ofdbox_folio_render::{CpuRenderer, RasterTarget, RenderOptions};

    struct PdfImageFonts;

    impl FontProvider for PdfImageFonts {
        fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
            let filename = match (request.bold, request.italic) {
                (true, true) => "KaTeX_Main-BoldItalic.ttf",
                (true, false) => "KaTeX_Main-Bold.ttf",
                (false, true) => "KaTeX_Main-Italic.ttf",
                (false, false) => "KaTeX_Main-Regular.ttf",
            };
            Ok(ratex_katex_fonts::ttf_bytes(filename).map(|bytes| Arc::from(bytes.as_ref())))
        }
    }

    let mut document = ofdbox_folio_pdf::hayro::HayroPdfDocument::open_bytes_with_fonts(
        bytes,
        Some(Box::new(PdfImageFonts)),
    )
    .map_err(|error| error.to_string())?;
    let page = document
        .load_page(page)
        .map_err(|error| error.to_string())?;
    let mut target =
        RasterTarget::from_size(page.content.size, 96.0).map_err(|error| error.to_string())?;
    let mut renderer = CpuRenderer::new(RenderOptions::default());
    renderer
        .render_page(&page, &mut target)
        .map_err(|error| error.to_string())?;
    let png = encode_rgba_png(
        target.data(),
        u32::from(target.width()),
        u32::from(target.height()),
    )?;
    Ok((png, u32::from(target.width()), u32::from(target.height())))
}

fn parse_image_size(
    options: Option<&str>,
    pixel_width: u32,
    pixel_height: u32,
    context: &ImageContext,
) -> (Option<(Twips, Twips)>, Vec<String>) {
    let mut width = None;
    let mut height = None;
    let mut scale = None;
    let mut keep_aspect = false;
    let mut warnings = Vec::new();
    if let Some(options) = options {
        for part in split_image_options(options) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (key, value) = match part.split_once('=') {
                Some((key, value)) => (key.trim(), Some(value.trim())),
                None => (part, None),
            };
            match key.to_ascii_lowercase().as_str() {
                "width" => match value.and_then(|value| parse_length(value, context)) {
                    Some(length) => width = Some(length),
                    None => warnings.push(format!(
                        "image option width could not be parsed: {}",
                        value.unwrap_or_default()
                    )),
                },
                "height" => match value.and_then(|value| parse_length(value, context)) {
                    Some(length) => height = Some(length),
                    None => warnings.push(format!(
                        "image option height could not be parsed: {}",
                        value.unwrap_or_default()
                    )),
                },
                "scale" => match value.and_then(|value| value.parse::<f64>().ok()) {
                    Some(value) if value.is_finite() && value > 0.0 => scale = Some(value),
                    _ => warnings.push(format!(
                        "image option scale is invalid: {}",
                        value.unwrap_or_default()
                    )),
                },
                "keepaspectratio" => match value.map(str::to_ascii_lowercase).as_deref() {
                    None | Some("true") | Some("yes") => keep_aspect = true,
                    Some("false") | Some("no") => keep_aspect = false,
                    _ => warnings.push(format!(
                        "image option keepaspectratio is invalid: {}",
                        value.unwrap_or_default()
                    )),
                },
                "angle" | "trim" | "clip" | "viewport" => {}
                other => warnings.push(format!("unsupported image option: {other}")),
            }
        }
    }

    let natural_width = f64::from(pixel_width) * 15.0;
    let natural_height = f64::from(pixel_height) * 15.0;
    if natural_width <= 0.0 || natural_height <= 0.0 {
        return (None, warnings);
    }
    let scale = scale.unwrap_or(1.0);
    let size = match (width, height) {
        (None, None) => (scale != 1.0).then(|| {
            (
                Twips((natural_width * scale).round() as i64),
                Twips((natural_height * scale).round() as i64),
            )
        }),
        (Some(width), None) => Some((
            width,
            Twips((width.0 as f64 * natural_height / natural_width).round() as i64),
        )),
        (None, Some(height)) => Some((
            Twips((height.0 as f64 * natural_width / natural_height).round() as i64),
            height,
        )),
        (Some(width), Some(height)) if keep_aspect => {
            let fit = (width.0 as f64 / natural_width).min(height.0 as f64 / natural_height);
            Some((
                Twips((natural_width * fit).round() as i64),
                Twips((natural_height * fit).round() as i64),
            ))
        }
        (Some(width), Some(height)) => Some((width, height)),
    };
    (size, warnings)
}

fn option_values(options: Option<&str>) -> Vec<String> {
    options
        .map(|options| {
            split_image_options(options)
                .into_iter()
                .map(|option| option.trim().to_ascii_lowercase())
                .filter(|option| !option.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn document_class_profile(class: &str) -> ClassProfile {
    match class {
        "article" | "scrartcl" | "extarticle" | "llncs" | "ieeetran" | "revtex4" | "exam"
        | "amsart" | "amsproc" | "elsarticle" | "acmart" => ClassProfile::Article,
        "report" | "scrreprt" | "extreport" => ClassProfile::Report,
        "book" | "scrbook" | "extbook" | "memoir" => ClassProfile::Book,
        "letter" | "brownletter" => ClassProfile::Letter,
        "beamer" => ClassProfile::Beamer,
        _ => ClassProfile::Unknown,
    }
}

fn paper_dimensions(paper: &str) -> Option<(Twips, Twips)> {
    match paper.trim().to_ascii_lowercase().as_str() {
        "a4paper" => Some((Twips::from_mm(210.0), Twips::from_mm(297.0))),
        "a5paper" => Some((Twips::from_mm(148.0), Twips::from_mm(210.0))),
        "b5paper" => Some((Twips::from_mm(176.0), Twips::from_mm(250.0))),
        "letterpaper" => Some((Twips::from_mm(215.9), Twips::from_mm(279.4))),
        "legalpaper" => Some((Twips::from_mm(215.9), Twips::from_mm(355.6))),
        "executivepaper" => Some((Twips::from_mm(184.15), Twips::from_mm(266.7))),
        _ => None,
    }
}

fn beamer_paper_size(options: &[String]) -> (Twips, Twips) {
    let (width, height) = options
        .iter()
        .find_map(|option| match option.as_str() {
            "aspectratio=169" => Some((160.0, 90.0)),
            "aspectratio=1610" => Some((160.0, 100.0)),
            "aspectratio=43" => Some((128.0, 96.0)),
            _ => None,
        })
        .unwrap_or((128.0, 96.0));
    (Twips::from_mm(height), Twips::from_mm(width))
}

fn tex_pt_to_twips(pt: f64) -> Twips {
    Twips::from_mm(pt * 25.4 / 72.27)
}

fn class_text_width(page_width: Twips, font_size: f64, two_column: bool) -> Twips {
    if two_column {
        return (page_width - Twips::from_mm(50.8)).max(Twips::from_mm(50.0));
    }
    let width = if font_size <= 10.5 {
        345.0
    } else if font_size <= 11.5 {
        360.0
    } else {
        390.0
    };
    tex_pt_to_twips(width)
}

fn split_image_options(options: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (index, character) in options.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&options[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&options[start..]);
    parts
}

fn split_box_option_parts(options: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    for (index, character) in options.char_indices() {
        match character {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            ',' if brace_depth == 0 && bracket_depth == 0 => {
                parts.push(&options[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&options[start..]);
    parts
}

fn strip_outer_braces(value: &str) -> String {
    let value = value.trim();
    let chars: Vec<char> = value.chars().collect();
    if chars.first() != Some(&'{') {
        return value.to_owned();
    }
    let mut position = 0usize;
    if let Some(inner) = take_group(&chars, &mut position)
        && position == chars.len()
    {
        return inner;
    }
    value.to_owned()
}

fn parse_box_options(options: &str) -> Vec<(String, Option<String>)> {
    split_box_option_parts(options)
        .into_iter()
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            match part.split_once('=') {
                Some((key, value)) => Some((
                    key.trim().to_ascii_lowercase(),
                    Some(strip_outer_braces(value)),
                )),
                None => Some((part.to_ascii_lowercase(), None)),
            }
        })
        .collect()
}

fn option_flag_enabled(value: Option<&str>) -> bool {
    !matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("false" | "0" | "no" | "off")
    )
}

fn parse_pdf_date(value: &str) -> Option<DateTime> {
    let value = value.trim();
    let value = value
        .strip_prefix("D:")
        .or_else(|| value.strip_prefix("d:"))
        .unwrap_or(value);
    let bytes = value.as_bytes();
    if bytes.len() < 14 || !bytes[..14].iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year = value[0..4].parse::<i32>().ok()?;
    let month = value[4..6].parse::<u8>().ok()?;
    let day = value[6..8].parse::<u8>().ok()?;
    let hour = value[8..10].parse::<u8>().ok()?;
    let minute = value[10..12].parse::<u8>().ok()?;
    let second = value[12..14].parse::<u8>().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut utc_offset_minutes = 0i16;
    let remainder = value[14..].trim();
    if let Some(sign) = remainder.chars().next()
        && matches!(sign, '+' | '-')
    {
        let digits = remainder[1..]
            .chars()
            .filter_map(|character| character.to_digit(10))
            .map(|digit| digit as i16)
            .collect::<Vec<_>>();
        let hours = if digits.len() >= 2 {
            digits[0] * 10 + digits[1]
        } else {
            0
        };
        let minutes = if digits.len() >= 4 {
            digits[2] * 10 + digits[3]
        } else {
            0
        };
        utc_offset_minutes = if sign == '-' {
            -(hours * 60 + minutes)
        } else {
            hours * 60 + minutes
        };
    }
    Some(DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        utc_offset_minutes,
    })
}

fn minipage_body_is_tall(body: &str) -> bool {
    body.lines().count() > 60 || body.chars().count() > 4000
}

fn parse_number_prefix(chars: &[char], position: &mut usize) -> Option<f64> {
    let start = *position;
    if matches!(chars.get(*position), Some('+' | '-')) {
        *position += 1;
    }
    let mut digits = false;
    while chars.get(*position).is_some_and(char::is_ascii_digit) {
        digits = true;
        *position += 1;
    }
    if chars.get(*position) == Some(&'.') {
        *position += 1;
        while chars.get(*position).is_some_and(char::is_ascii_digit) {
            digits = true;
            *position += 1;
        }
    }
    if !digits {
        *position = start;
        return None;
    }
    chars[start..*position]
        .iter()
        .collect::<String>()
        .parse()
        .ok()
}

fn empty_header_footer() -> HeaderFooter {
    HeaderFooter { blocks: Vec::new() }
}

fn fancy_placements(positions: Option<&str>, area: FancyArea) -> Vec<FancyPlacement> {
    let tokens: Vec<&str> = positions
        .map(|positions| {
            positions
                .split(',')
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut placements = Vec::new();
    if tokens.is_empty() {
        for slot in [FancySlot::Left, FancySlot::Center, FancySlot::Right] {
            placements.push(FancyPlacement {
                header: area != FancyArea::Footer,
                footer: area != FancyArea::Header,
                slot,
                even: true,
                odd: true,
            });
        }
        return placements;
    }
    for token in tokens {
        let mut has_header = false;
        let mut has_footer = false;
        let mut has_even = false;
        let mut has_odd = false;
        let mut slots = Vec::new();
        for character in token
            .chars()
            .map(|character| character.to_ascii_uppercase())
        {
            match character {
                'H' => has_header = true,
                'F' => has_footer = true,
                'E' => has_even = true,
                'O' => has_odd = true,
                'L' => slots.push(FancySlot::Left),
                'C' => slots.push(FancySlot::Center),
                'R' => slots.push(FancySlot::Right),
                _ => {}
            }
        }
        if !has_header && !has_footer && !has_even && !has_odd && slots.is_empty() {
            continue;
        }
        let (header, footer) = match area {
            FancyArea::Header => (true, false),
            FancyArea::Footer => (false, true),
            FancyArea::Both => (has_header || !has_footer, has_footer || !has_header),
        };
        let even = has_even || !has_odd;
        let odd = has_odd || !has_even;
        if slots.is_empty() {
            slots.extend([FancySlot::Left, FancySlot::Center, FancySlot::Right]);
        }
        for slot in slots {
            placements.push(FancyPlacement {
                header,
                footer,
                slot,
                even,
                odd,
            });
        }
    }
    placements
}

fn parse_length_prefix(value: &str, context: &ImageContext) -> Option<Twips> {
    let value = value.trim();
    if let Some(length) = parse_length_allow_zero(value, context) {
        return Some(length);
    }
    let first = value.split_whitespace().next()?;
    parse_length_allow_zero(first, context)
}

fn parse_length(value: &str, context: &ImageContext) -> Option<Twips> {
    parse_length_allow_zero(value, context).filter(|length| length.0 > 0)
}

fn parse_length_allow_zero(value: &str, context: &ImageContext) -> Option<Twips> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains('\\') {
        let chars: Vec<char> = value.chars().collect();
        let mut position = 0usize;
        let factor = parse_number_prefix(&chars, &mut position).unwrap_or(1.0);
        skip_whitespace(&chars, &mut position);
        if chars.get(position) != Some(&'\\') {
            return None;
        }
        position += 1;
        let command = parse_command_name(&chars, &mut position);
        if chars[position..]
            .iter()
            .any(|character| !character.is_whitespace())
        {
            return None;
        }
        let base = match command.as_str() {
            "textwidth" | "linewidth" | "hsize" => context.text_width,
            "columnwidth" => context.column_width,
            "textheight" => context.text_height,
            "paperwidth" => context.page_width,
            "paperheight" => context.page_height,
            _ => return None,
        };
        let length = (base.0 as f64 * factor).round() as i64;
        return (length >= 0).then_some(Twips(length));
    }

    let chars: Vec<char> = value.chars().collect();
    let mut position = 0usize;
    let number = parse_number_prefix(&chars, &mut position)?;
    let unit = chars[position..].iter().collect::<String>();
    let unit = unit.trim();
    let factor = match unit {
        "cm" => 566.929,
        "mm" => 56.6929,
        "in" => 1440.0,
        "pt" => 20.0,
        "pc" => 240.0,
        "bp" => 20.0,
        "px" => 15.0,
        "em" => context.em.0 as f64,
        "ex" => context.em.0 as f64 / 2.0,
        _ => return None,
    };
    let length = (number * factor).round() as i64;
    (length >= 0).then_some(Twips(length))
}

fn parse_graphics_paths(value: &str) -> Vec<String> {
    let chars: Vec<char> = value.chars().collect();
    let mut paths = Vec::new();
    let mut position = 0usize;
    let mut found_group = false;
    while position < chars.len() {
        if chars[position] == '{' {
            found_group = true;
            let Some(inner) = take_group(&chars, &mut position) else {
                break;
            };
            let inner = inner.trim();
            if !inner.is_empty() {
                paths.push(inner.to_owned());
            }
        } else {
            position += 1;
        }
    }
    if !found_group {
        let value = value.trim();
        if !value.is_empty() {
            paths.push(value.to_owned());
        }
    }
    paths
}

fn strip_placement(content: &str) -> &str {
    let content = content.trim_start();
    let Some(rest) = content.strip_prefix('[') else {
        return content;
    };
    let Some(end) = rest.find(']') else {
        return content;
    };
    rest[end + 1..].trim_start()
}

fn strip_caption_command(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix("\\subcaption") {
        return Some(rest);
    }
    let rest = line.strip_prefix("\\caption")?;
    if rest
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic())
    {
        return None;
    }
    Some(rest)
}

fn subfigure_arguments(content: &str) -> (Option<String>, Option<String>, String) {
    let chars: Vec<char> = content.trim_start().chars().collect();
    let mut position = 0usize;
    let placement = take_optional(&chars, &mut position);
    skip_whitespace(&chars, &mut position);
    let width = if chars.get(position) == Some(&'{') {
        take_group(&chars, &mut position)
    } else {
        None
    };
    (placement, width, chars[position..].iter().collect())
}

fn extract_first_group(text: &str) -> Option<(String, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut start = None;
    let mut depth = 0usize;
    let mut escaped = false;
    for (index, character) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        match character {
            '{' => {
                if start.is_none() {
                    start = Some(index);
                }
                depth += 1;
            }
            '}' if start.is_some() => {
                depth -= 1;
                if depth == 0 {
                    let start = start.expect("group start");
                    let content = chars[start + 1..index].iter().collect();
                    let rest = chars[index + 1..].iter().collect();
                    return Some((content, rest));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_frame_header(content: &str) -> (Option<String>, String) {
    let mut rest = content.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix('<')
            && let Some(end) = after.find('>')
        {
            rest = after[end + 1..].trim_start();
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(end) = after.find(']')
        {
            rest = after[end + 1..].trim_start();
            continue;
        }
        break;
    }
    if rest.starts_with('{')
        && let Some((title, after)) = extract_first_group(rest)
        && (after.trim().is_empty() || after.starts_with(char::is_whitespace))
    {
        return (Some(title), after.trim_start().to_owned());
    }
    (None, rest.to_owned())
}

fn parse_environment_start(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("\\begin{")?;
    let end = rest.find('}')?;
    Some((
        rest[..end].trim().to_owned(),
        rest[end + 1..].trim().to_owned(),
    ))
}

fn is_display_math_environment(name: &str) -> bool {
    matches!(
        name,
        "equation"
            | "equation*"
            | "align"
            | "align*"
            | "gather"
            | "gather*"
            | "multline"
            | "multline*"
            | "eqnarray"
            | "eqnarray*"
            | "displaymath"
    )
}

fn inline_display_math_environment(line: &str) -> Option<(usize, String, String)> {
    let token = "\\begin{";
    let mut search = 0usize;
    while let Some(relative) = line[search..].find(token) {
        let position = search + relative;
        let name_start = position + token.len();
        let rest = &line[name_start..];
        let Some(end) = rest.find('}') else {
            break;
        };
        let name = &rest[..end];
        let body_start = name_start + end + 1;
        let preceded_by_backslash =
            position > 0 && line.as_bytes().get(position - 1) == Some(&b'\\');
        if !preceded_by_backslash
            && !line[..position].trim().is_empty()
            && is_display_math_environment(name)
        {
            return Some((position, name.to_owned(), line[body_start..].to_owned()));
        }
        search = body_start;
    }
    None
}

/// LaTeX's `\begin` resolves its argument as a control sequence.  The
/// sectioning commands are therefore callable as fake environments, e.g.
/// `\begin{section}{Title}`, and TeX produces a numbered section heading.
fn environment_heading_line(line: &str) -> Option<String> {
    const HEADINGS: [&str; 7] = [
        "part",
        "chapter",
        "section",
        "subsection",
        "subsubsection",
        "paragraph",
        "subparagraph",
    ];
    for name in HEADINGS {
        let prefix = format!("\\begin{{{name}}}");
        if let Some(rest) = line.strip_prefix(&prefix) {
            let rest = rest.trim_start();
            if rest.starts_with('{') || rest.starts_with('[') {
                return Some(format!("\\{name}{rest}"));
            }
        }
    }
    None
}

const HEADING_COMMANDS: [&str; 6] = [
    "chapter",
    "section",
    "subsection",
    "subsubsection",
    "paragraph",
    "subparagraph",
];

fn heading_command_index(name: &str) -> Option<usize> {
    HEADING_COMMANDS
        .iter()
        .position(|command| *command == name.trim())
}

fn heading_command_for_level(level: u8, uses_chapters: bool) -> Option<&'static str> {
    let index = usize::from(level.checked_sub(1)?) + usize::from(!uses_chapters);
    HEADING_COMMANDS.get(index).copied()
}

fn parse_heading_line(line: &str, uses_chapters: bool) -> Option<ParsedHeading> {
    let (name, mut position) = leading_command(line)?;
    let level = match name.as_str() {
        "chapter" => 1,
        "section" => 1 + u8::from(uses_chapters),
        "subsection" => 2 + u8::from(uses_chapters),
        "subsubsection" => 3 + u8::from(uses_chapters),
        "paragraph" => 4 + u8::from(uses_chapters),
        "subparagraph" => 5 + u8::from(uses_chapters),
        _ => return None,
    };
    let chars: Vec<char> = line.chars().collect();
    let starred = chars.get(position) == Some(&'*');
    if starred {
        position += 1;
    }
    let _ = take_optional(&chars, &mut position);
    let title = take_argument(&chars, &mut position)?;
    let trailing: String = chars[position..].iter().collect();
    let labels = parse_label_arguments(&trailing)?;
    Some(ParsedHeading {
        level,
        title,
        starred,
        labels,
    })
}

fn parse_label_arguments(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut position = 0usize;
    let mut labels = Vec::new();
    while position < chars.len() {
        skip_whitespace(&chars, &mut position);
        if position >= chars.len() {
            break;
        }
        if chars[position] != '\\' {
            return None;
        }
        position += 1;
        let command = parse_command_name(&chars, &mut position);
        if command != "label" {
            return None;
        }
        labels.push(take_argument(&chars, &mut position)?);
    }
    Some(labels)
}

fn leading_command(line: &str) -> Option<(String, usize)> {
    if !line.starts_with('\\') {
        return None;
    }
    let chars: Vec<char> = line.chars().collect();
    let mut position = 1usize;
    let name = parse_command_name(&chars, &mut position);
    (!name.is_empty()).then_some((name, position))
}

/// Split a leading TeX-style `<command> = <value>` assignment from a line.
///
/// Only simple assignments are recognized here: the value is a brace group,
/// one control sequence, or one whitespace-delimited token. The remainder is
/// returned so any following document text is not lost.
fn split_simple_assignment(line: &str) -> Option<(String, String, String)> {
    let (name, position) = leading_command(line)?;
    let chars: Vec<char> = line.chars().collect();
    let mut index = position;
    skip_whitespace(&chars, &mut index);
    if chars.get(index) != Some(&'=') {
        return None;
    }
    index += 1;
    skip_whitespace(&chars, &mut index);
    if index >= chars.len() {
        return None;
    }
    let value = if chars[index] == '{' {
        take_group(&chars, &mut index)?
    } else if chars[index] == '\\' {
        let start = index;
        index += 1;
        let _ = parse_command_name(&chars, &mut index);
        chars[start..index].iter().collect::<String>()
    } else {
        let start = index;
        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }
        chars[start..index].iter().collect::<String>()
    };
    if value.is_empty() {
        return None;
    }
    let remainder = chars[index..]
        .iter()
        .collect::<String>()
        .trim_start()
        .to_owned();
    Some((name, value, remainder))
}

/// Check whether a block line consists only of local layout setup that this
/// reader consumes without applying, such as table row spacing, column
/// separation and list indentation assignments.
fn strip_layout_setup_lines(text: &str) -> String {
    if !text.lines().any(is_layout_setup_line) {
        return text.to_owned();
    }
    text.lines()
        .filter(|line| !is_layout_setup_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_layout_setup_line(line: &str) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let mut position = 0usize;
    skip_whitespace(&chars, &mut position);
    if position >= chars.len() {
        return false;
    }
    if chars[position] == '{' {
        position += 1;
    }
    let mut consumed = false;
    loop {
        skip_whitespace(&chars, &mut position);
        if position >= chars.len() || chars[position] == '}' {
            break;
        }
        if !consume_layout_setup_item(&chars, &mut position) {
            return false;
        }
        consumed = true;
    }
    if !consumed {
        return false;
    }
    while position < chars.len() {
        skip_whitespace(&chars, &mut position);
        if chars.get(position) != Some(&'}') {
            return false;
        }
        position += 1;
    }
    true
}

fn consume_layout_setup_item(chars: &[char], position: &mut usize) -> bool {
    let start = *position;
    if chars.get(*position) != Some(&'\\') {
        return false;
    }
    *position += 1;
    let command = parse_command_name(chars, position);
    match command.as_str() {
        "def" => {
            skip_whitespace(chars, position);
            if chars.get(*position) != Some(&'\\') {
                *position = start;
                return false;
            }
            *position += 1;
            let target = parse_command_name(chars, position);
            if target != "arraystretch" {
                *position = start;
                return false;
            }
            skip_whitespace(chars, position);
            if chars.get(*position) != Some(&'{') || take_group(chars, position).is_none() {
                *position = start;
                return false;
            }
            true
        }
        "tabcolsep" | "arrayrulewidth" | "doublerulesep" | "leftskip" | "rightskip"
        | "parindent" | "parskip" | "baselineskip" | "fboxsep" | "fboxrule" => {
            skip_whitespace(chars, position);
            if chars.get(*position) == Some(&'=') {
                *position += 1;
            }
            skip_whitespace(chars, position);
            if consume_tex_dimension(chars, position) {
                true
            } else {
                *position = start;
                false
            }
        }
        _ => {
            *position = start;
            false
        }
    }
}

fn consume_tex_dimension(chars: &[char], position: &mut usize) -> bool {
    let saved = *position;
    skip_whitespace(chars, position);
    if matches!(chars.get(*position), Some('+' | '-')) {
        *position += 1;
    }
    skip_whitespace(chars, position);
    let mut has_digit = false;
    let mut has_dot = false;
    while let Some(character) = chars.get(*position) {
        if character.is_ascii_digit() {
            has_digit = true;
            *position += 1;
        } else if *character == '.' && !has_dot {
            has_dot = true;
            *position += 1;
        } else {
            break;
        }
    }
    skip_whitespace(chars, position);
    if chars.get(*position) == Some(&'\\') {
        *position += 1;
        let _ = parse_command_name(chars, position);
        return true;
    }
    if has_digit {
        let unit_start = *position;
        while chars
            .get(*position)
            .is_some_and(|character| character.is_ascii_alphabetic())
        {
            *position += 1;
        }
        if *position > unit_start {
            return true;
        }
    }
    *position = saved;
    false
}

fn has_unclosed_brace_group(text: &str) -> bool {
    let mut depth = 0i32;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    depth > 0
}

fn latex_text_symbol(command: &str) -> Option<&'static str> {
    match command {
        "LaTeX" => Some("LaTeX"),
        "TeX" => Some("TeX"),
        "textbackslash" => Some("\\"),
        "textasciitilde" => Some("~"),
        "textasciicircum" => Some("^"),
        "textbar" => Some("|"),
        "textless" => Some("<"),
        "textgreater" => Some(">"),
        "textendash" => Some("–"),
        "textemdash" => Some("—"),
        "textellipsis" | "ldots" | "dots" => Some("…"),
        "textbullet" => Some("•"),
        "textasteriskcentered" => Some("*"),
        "textperiodcentered" => Some("·"),
        "textquotesingle" => Some("'"),
        "textquotedbl" => Some("\""),
        "textquotedblleft" => Some("“"),
        "textquotedblright" => Some("”"),
        "textquoteleft" => Some("‘"),
        "textquoteright" => Some("’"),
        "textunderscore" => Some("_"),
        "textbraceleft" => Some("{"),
        "textbraceright" => Some("}"),
        "textdollar" => Some("$"),
        "textsection" => Some("§"),
        "textparagraph" => Some("¶"),
        "textpounds" | "pounds" => Some("£"),
        "texteuro" => Some("€"),
        "textyen" => Some("¥"),
        "copyright" => Some("©"),
        "textregistered" => Some("®"),
        "texttrademark" => Some("™"),
        "textdegree" => Some("°"),
        "textdagger" => Some("†"),
        "textdaggerdbl" => Some("‡"),
        "textquestiondown" => Some("¿"),
        "textexclamdown" => Some("¡"),
        "i" => Some("ı"),
        "j" => Some("ȷ"),
        "o" => Some("ø"),
        "O" => Some("Ø"),
        "aa" => Some("å"),
        "AA" => Some("Å"),
        "ae" => Some("æ"),
        "AE" => Some("Æ"),
        "oe" => Some("œ"),
        "OE" => Some("Œ"),
        "ss" => Some("ß"),
        "l" => Some("ł"),
        "L" => Some("Ł"),
        "dh" => Some("ð"),
        "DH" => Some("Ð"),
        "th" => Some("þ"),
        "TH" => Some("Þ"),
        _ => None,
    }
}

fn accent_combining_mark(command: &str) -> Option<char> {
    match command {
        "'" => Some('\u{0301}'),
        "`" => Some('\u{0300}'),
        "^" => Some('\u{0302}'),
        "\"" => Some('\u{0308}'),
        "~" => Some('\u{0303}'),
        "." => Some('\u{0307}'),
        "c" => Some('\u{0327}'),
        "v" => Some('\u{030c}'),
        "u" => Some('\u{0306}'),
        "H" => Some('\u{030b}'),
        "r" => Some('\u{030a}'),
        "k" => Some('\u{0328}'),
        "d" => Some('\u{0323}'),
        "b" => Some('\u{0331}'),
        _ => None,
    }
}

fn replace_latex_command(text: &str, command: &str, replacement: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != '\\' {
            output.push(chars[index]);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        let name = parse_command_name(&chars, &mut index);
        if name == command {
            output.push_str(replacement);
        } else {
            output.extend(chars[start..index].iter());
        }
    }
    output
}

fn scan_environment_segment(
    segment: &str,
    start: &str,
    end: &str,
    depth: &mut usize,
    output: &mut String,
) -> Option<String> {
    let mut cursor = 0usize;
    while cursor < segment.len() {
        let start_position = segment[cursor..]
            .find(start)
            .map(|relative| cursor + relative);
        let end_position = segment[cursor..]
            .find(end)
            .map(|relative| cursor + relative);
        match (start_position, end_position) {
            (Some(start_position), Some(end_position)) if start_position < end_position => {
                output.push_str(&segment[cursor..start_position]);
                output.push_str(start);
                *depth += 1;
                cursor = start_position + start.len();
            }
            (_, Some(end_position)) => {
                output.push_str(&segment[cursor..end_position]);
                if *depth == 1 {
                    return Some(segment[end_position + end.len()..].to_owned());
                }
                output.push_str(end);
                *depth -= 1;
                cursor = end_position + end.len();
            }
            (Some(start_position), None) => {
                output.push_str(&segment[cursor..start_position]);
                output.push_str(start);
                *depth += 1;
                cursor = start_position + start.len();
            }
            (None, None) => {
                output.push_str(&segment[cursor..]);
                break;
            }
        }
    }
    None
}

fn split_items(content: &str) -> Vec<ListItem> {
    let chars: Vec<char> = content.chars().collect();
    let mut items = Vec::new();
    let mut current = String::new();
    let mut label = None;
    let mut environment_depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' {
            let mut position = index + 1;
            let name = parse_command_name(&chars, &mut position);
            if name == "begin" {
                environment_depth += 1;
            } else if name == "end" {
                environment_depth = environment_depth.saturating_sub(1);
            } else if name == "item" && environment_depth == 0 {
                if !current.trim().is_empty() || label.is_some() {
                    items.push(ListItem {
                        label: label.take(),
                        content: std::mem::take(&mut current),
                    });
                } else {
                    current.clear();
                }
                let mut probe = position;
                skip_whitespace(&chars, &mut probe);
                let mut after = position;
                if chars.get(probe) == Some(&'[')
                    && let Some(value) = take_optional(&chars, &mut probe)
                {
                    label = Some(value);
                    after = probe;
                }
                index = after;
                continue;
            }
        }
        current.push(chars[index]);
        index += 1;
    }
    if !current.trim().is_empty() || label.is_some() {
        items.push(ListItem {
            label,
            content: current,
        });
    }
    items
}

fn split_leading_multicols(text: &str) -> Option<(String, String, String)> {
    let trimmed = text.trim_start();
    let environment = if trimmed.starts_with("\\begin{multicols*}") {
        "multicols*"
    } else if trimmed.starts_with("\\begin{multicols}") {
        "multicols"
    } else {
        return None;
    };
    let (inner, end) = extract_list_environment(trimmed, 0, environment)?;
    Some((environment.to_owned(), inner, trimmed[end..].to_owned()))
}

fn strip_leading_layout_commands(text: &str) -> String {
    let mut rest = text.trim_start().to_owned();
    loop {
        let chars: Vec<char> = rest.chars().collect();
        if chars.first() != Some(&'\\') {
            return rest;
        }
        let mut position = 1usize;
        let command = parse_command_name(&chars, &mut position);
        if command != "setlength" && command != "addtolength" {
            return rest;
        }
        let mut cursor = position;
        let first = take_argument(&chars, &mut cursor);
        let second = take_argument(&chars, &mut cursor);
        if first.is_none() || second.is_none() {
            return rest;
        }
        rest = chars[cursor..].iter().collect::<String>();
        rest = rest.trim_start().to_owned();
    }
}

fn find_next_list_environment(text: &str, from: usize) -> Option<(usize, String)> {
    const ENVIRONMENTS: &[&str] = &[
        "itemize",
        "enumerate",
        "description",
        "equation",
        "equation*",
        "displaymath",
        "math",
        "align",
        "align*",
        "gather",
        "gather*",
        "multline",
        "multline*",
        "eqnarray",
        "eqnarray*",
        "multicols",
        "multicols*",
        "center",
        "flushleft",
        "flushright",
        "quote",
        "quotation",
        "verbatim",
        "lstlisting",
        "figure",
        "figure*",
        "table",
        "table*",
        "subfigure",
        "tabular",
        "tabular*",
        "tabularx",
        "longtable",
        "tcolorbox",
        "mdframed",
        "framed",
        "minipage",
        "wrapfigure",
        "wraptable",
    ];
    let mut best: Option<(usize, String)> = None;
    for environment in ENVIRONMENTS {
        let token = format!("\\begin{{{environment}}}");
        if let Some(relative) = text[from..].find(&token) {
            let position = from + relative;
            if best
                .as_ref()
                .is_none_or(|(best_position, _)| position < *best_position)
            {
                best = Some((position, (*environment).to_owned()));
            }
        }
    }
    best
}

fn extract_list_environment(
    text: &str,
    start: usize,
    environment: &str,
) -> Option<(String, usize)> {
    let begin_token = format!("\\begin{{{environment}}}");
    let end_token = format!("\\end{{{environment}}}");
    let content_start = start + begin_token.len();
    let mut depth = 1usize;
    let mut cursor = content_start;
    loop {
        let begin = text[cursor..]
            .find(&begin_token)
            .map(|relative| cursor + relative);
        let end = text[cursor..]
            .find(&end_token)
            .map(|relative| cursor + relative);
        match (begin, end) {
            (Some(begin), Some(end)) if begin < end => {
                depth += 1;
                cursor = begin + begin_token.len();
            }
            (_, Some(end)) => {
                depth -= 1;
                if depth == 0 {
                    return Some((text[content_start..end].to_owned(), end + end_token.len()));
                }
                cursor = end + end_token.len();
            }
            (Some(begin), None) => {
                depth += 1;
                cursor = begin + begin_token.len();
            }
            (None, None) => return None,
        }
    }
}

fn next_list_display_token(text: &str, from: usize, token: &str) -> Option<usize> {
    text.get(from..)?
        .find(token)
        .map(|relative| from + relative)
}

fn find_next_list_display_math(text: &str, from: usize) -> Option<(usize, String, usize)> {
    let mut search = from;
    loop {
        let mut bracket = next_list_display_token(text, search, "\\[");
        while let Some(position) = bracket {
            if position > 0 && text.as_bytes().get(position - 1) == Some(&b'\\') {
                bracket = next_list_display_token(text, position + 1, "\\[");
            } else {
                break;
            }
        }
        let double = next_list_display_token(text, search, "$$");
        let (opening, token) = match (bracket, double) {
            (Some(bracket), Some(double)) if double < bracket => (double, "$$"),
            (Some(bracket), _) => (bracket, "\\["),
            (None, Some(double)) => (double, "$$"),
            (None, None) => return None,
        };
        let closer = if token == "\\[" { "\\]" } else { "$$" };
        let content_start = opening + token.len();
        if let Some(relative) = text.get(content_start..)?.find(closer) {
            let content_end = content_start + relative;
            return Some((
                opening,
                text[content_start..content_end].to_owned(),
                content_end + closer.len(),
            ));
        }
        search = opening + 1;
    }
}

fn split_list_body(content: &str) -> Vec<ListSegment> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;
    loop {
        let environment = find_next_list_environment(content, cursor);
        let display_math = find_next_list_display_math(content, cursor);
        let environment_start = environment.as_ref().map(|(position, _)| *position);
        let display_start = display_math.as_ref().map(|(position, _, _)| *position);
        let use_environment = match (environment_start, display_start) {
            (Some(environment), Some(display)) => environment <= display,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if use_environment {
            let (start, environment) = environment.expect("environment candidate checked above");
            let Some((inner, end)) = extract_list_environment(content, start, &environment) else {
                break;
            };
            if start > cursor {
                segments.push(ListSegment::Text(content[cursor..start].to_owned()));
            }
            segments.push(ListSegment::Environment {
                environment,
                content: inner,
            });
            cursor = end;
        } else {
            let (start, source, end) = display_math.expect("display math candidate checked above");
            if start > cursor {
                segments.push(ListSegment::Text(content[cursor..start].to_owned()));
            }
            segments.push(ListSegment::Environment {
                environment: "displaymath".to_owned(),
                content: source,
            });
            cursor = end;
        }
    }
    if cursor < content.len() {
        segments.push(ListSegment::Text(content[cursor..].to_owned()));
    }
    segments
}

fn split_list_options(content: &str, kind: ListKind) -> (ListSpec, String) {
    let chars: Vec<char> = content.chars().collect();
    let mut position = 0usize;
    skip_whitespace(&chars, &mut position);
    let mut spec = ListSpec::default();
    if chars.get(position) == Some(&'[')
        && let Some(options) = take_optional(&chars, &mut position)
    {
        spec = parse_list_spec(&options, kind);
    }
    (spec, chars[position..].iter().collect())
}

fn split_list_option_parts(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    for character in text.chars() {
        match character {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            ',' if brace_depth == 0 && bracket_depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(character);
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

fn parse_list_spec(options: &str, _kind: ListKind) -> ListSpec {
    let mut spec = ListSpec::default();
    for part in split_list_option_parts(options) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((key, value)) = split_list_option(part) {
            let key = key.trim().to_ascii_lowercase();
            let value = strip_option_braces(value);
            match key.as_str() {
                "label" => spec.label = Some(value.to_owned()),
                "start" => spec.start = value.parse().ok(),
                "resume" if value != "false" => spec.resume = true,
                _ => {}
            }
            continue;
        }
        let key = part.to_ascii_lowercase();
        match key.as_str() {
            "resume" | "resume*" => spec.resume = true,
            "nosep" | "noitemsep" | "nolistsep" | "parsep" | "partopsep" | "topsep" | "itemsep"
            | "leftmargin" | "left" | "align" | "wide" => {}
            _ => {
                if spec.legacy_label.is_none() {
                    spec.legacy_label = Some(part.to_owned());
                }
            }
        }
    }
    spec
}

fn split_list_option(part: &str) -> Option<(&str, &str)> {
    let mut brace_depth = 0usize;
    for (index, character) in part.char_indices() {
        match character {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '=' if brace_depth == 0 => return Some((&part[..index], &part[index + 1..])),
            _ => {}
        }
    }
    None
}

fn merge_list_spec(target: &mut ListSpec, source: &ListSpec) {
    if source.label.is_some() {
        target.label = source.label.clone();
        target.legacy_label = None;
    } else if source.legacy_label.is_some() {
        target.legacy_label = source.legacy_label.clone();
        target.label = None;
    }
    if source.start.is_some() {
        target.start = source.start;
    }
    target.resume |= source.resume;
}

fn list_pattern(spec: &ListSpec, kind: ListKind, depth: usize) -> String {
    match kind {
        ListKind::Itemize => spec
            .label
            .clone()
            .or_else(|| spec.legacy_label.clone())
            .unwrap_or_else(|| default_itemize_bullet(depth).to_owned()),
        ListKind::Enumerate => {
            if let Some(label) = spec.label.as_deref() {
                label.to_owned()
            } else if let Some(label) = spec.legacy_label.as_deref() {
                legacy_enumerate_pattern(label)
            } else {
                default_enumerate_pattern(depth).to_owned()
            }
        }
        ListKind::Description => String::new(),
    }
}

fn legacy_enumerate_pattern(label: &str) -> String {
    let label = label.trim();
    if label.contains('\\') {
        return label.to_owned();
    }
    for (index, character) in label.char_indices() {
        let replacement = match character {
            'A' => "\\Alph*",
            'a' => "\\alph*",
            'I' => "\\Roman*",
            'i' => "\\roman*",
            '1' => "\\arabic*",
            _ => continue,
        };
        let mut pattern = String::new();
        pattern.push_str(&label[..index]);
        pattern.push_str(replacement);
        pattern.push_str(&label[index + character.len_utf8()..]);
        return pattern;
    }
    label.to_owned()
}

fn default_itemize_bullet(depth: usize) -> &'static str {
    match depth % 4 {
        0 => "•",
        1 => "–",
        2 => "*",
        _ => "·",
    }
}

fn default_enumerate_pattern(depth: usize) -> &'static str {
    match depth {
        0 => "\\arabic*.",
        1 => "(\\alph*)",
        2 => "\\roman*.",
        3 => "\\Alph*.",
        _ => "\\arabic*.",
    }
}

fn format_list_label(pattern: &str, counter: usize) -> String {
    let value = counter.to_string();
    let mut output = pattern
        .replace("\\Alph*", &format_alpha(counter, true))
        .replace("\\alph*", &format_alpha(counter, false))
        .replace("\\Roman*", &format_roman(counter, true))
        .replace("\\roman*", &format_roman(counter, false))
        .replace("\\arabic*", &value);
    let chars: Vec<char> = output.chars().collect();
    output.clear();
    let mut position = 0usize;
    while position < chars.len() {
        if chars[position] == '\\' {
            let mut command_position = position + 1;
            let name = parse_command_name(&chars, &mut command_position);
            if let Some(symbol) = match name.as_str() {
                "textbullet" => Some("•"),
                "textendash" => Some("–"),
                "textemdash" => Some("—"),
                "textasteriskcentered" => Some("*"),
                "textperiodcentered" => Some("·"),
                "textellipsis" => Some("…"),
                _ => None,
            } {
                output.push_str(symbol);
            }
            position = command_position;
            continue;
        }
        if chars[position] != '{' && chars[position] != '}' {
            output.push(chars[position]);
        }
        position += 1;
    }
    output.trim().to_owned()
}

fn format_alpha(counter: usize, uppercase: bool) -> String {
    if counter == 0 {
        return String::new();
    }
    let mut remaining = counter;
    let mut letters = Vec::new();
    while remaining > 0 {
        remaining -= 1;
        letters.push((b'a' + (remaining % 26) as u8) as char);
        remaining /= 26;
    }
    letters.reverse();
    let text: String = letters.into_iter().collect();
    if uppercase {
        text.to_ascii_uppercase()
    } else {
        text
    }
}

fn format_roman(counter: usize, uppercase: bool) -> String {
    if counter == 0 || counter > 3999 {
        return counter.to_string();
    }
    let mut remaining = counter;
    let mut output = String::new();
    for (value, symbol) in [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ] {
        while remaining >= value {
            output.push_str(symbol);
            remaining -= value;
        }
    }
    if uppercase {
        output.to_ascii_uppercase()
    } else {
        output
    }
}

fn normalize_list_marker(marker: &str) -> String {
    if marker.is_empty() {
        return String::new();
    }
    if marker.chars().last().is_some_and(char::is_whitespace) {
        marker.to_owned()
    } else {
        format!("{marker} ")
    }
}

fn extract_labels(text: &str) -> (String, Vec<String>) {
    let chars: Vec<char> = text.chars().collect();
    let mut content = String::new();
    let mut labels = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' {
            let mut position = index + 1;
            let command = parse_command_name(&chars, &mut position);
            if command == "label"
                && let Some(label) = take_group(&chars, &mut position)
            {
                labels.push(label);
                index = position;
                continue;
            }
        }
        content.push(chars[index]);
        index += 1;
    }
    (content, labels)
}

fn split_math_rows(content: &str) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut environment_depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let character = chars[index];
        match character {
            '{' => {
                brace_depth += 1;
                current.push(character);
                index += 1;
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(character);
                index += 1;
            }
            '\\' if chars.get(index + 1) == Some(&'\\')
                && brace_depth == 0
                && environment_depth == 0 =>
            {
                rows.push(std::mem::take(&mut current));
                index += 2;
            }
            '\\' => {
                let mut position = index + 1;
                let command = parse_command_name(&chars, &mut position);
                if command == "begin" {
                    environment_depth += 1;
                } else if command == "end" {
                    environment_depth = environment_depth.saturating_sub(1);
                }
                current.push('\\');
                current.push_str(&command);
                index = position;
            }
            _ => {
                current.push(character);
                index += 1;
            }
        }
    }
    rows.push(current);
    rows
}

/// Convert an `eqnarray` row (`lhs &=& rhs`) into an `align` row (`lhs &= rhs`).
fn normalize_eqnarray_row(row: &str) -> String {
    let chars: Vec<char> = row.chars().collect();
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut environment_depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let character = chars[index];
        match character {
            '{' => {
                brace_depth += 1;
                current.push(character);
                index += 1;
            }
            '}' => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(character);
                index += 1;
            }
            '&' if brace_depth == 0 && environment_depth == 0 => {
                cells.push(std::mem::take(&mut current));
                index += 1;
            }
            '\\' => {
                let mut position = index + 1;
                let command = parse_command_name(&chars, &mut position);
                if command == "begin" {
                    environment_depth += 1;
                } else if command == "end" {
                    environment_depth = environment_depth.saturating_sub(1);
                }
                current.push('\\');
                current.push_str(&command);
                index = position;
            }
            _ => {
                current.push(character);
                index += 1;
            }
        }
    }
    cells.push(current);
    if cells.len() == 3 {
        format!("{}&{}{}", cells[0], cells[1], cells[2])
    } else {
        row.to_owned()
    }
}

fn split_table_rows(content: &str) -> Vec<String> {
    let chars: Vec<char> = content.chars().collect();
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
                index += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
                index += 1;
            }
            '\\' if depth == 0 && chars.get(index + 1) == Some(&'\\') => {
                rows.push(std::mem::take(&mut current));
                index += 2;
                if chars.get(index) == Some(&'*') {
                    index += 1;
                }
                if chars.get(index) == Some(&'[') {
                    let _ = take_optional(&chars, &mut index);
                }
            }
            '\\' => {
                let mut position = index + 1;
                let name = parse_command_name(&chars, &mut position);
                current.push('\\');
                current.push_str(&name);
                index = position;
            }
            _ => {
                current.push(ch);
                index += 1;
            }
        }
    }
    rows.push(current);
    rows
}

fn split_table_cells(row: &str) -> Vec<String> {
    let chars: Vec<char> = row.chars().collect();
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
                index += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
                index += 1;
            }
            '&' if depth == 0 => {
                cells.push(std::mem::take(&mut current));
                index += 1;
            }
            '\\' => {
                current.push('\\');
                index += 1;
                if let Some(next) = chars.get(index) {
                    current.push(*next);
                    index += 1;
                }
            }
            _ => {
                current.push(ch);
                index += 1;
            }
        }
    }
    cells.push(current);
    cells
}

#[derive(Clone, Copy, Debug)]
struct TableColumnSpec {
    width: ColumnWidth,
    align: Align,
    vertical: VerticalAlign,
}

struct TableRawCell {
    text: String,
    span: usize,
    multirow: usize,
    align: Option<Align>,
    natural_width: bool,
}

struct TableData {
    rows: Vec<String>,
    header_rows: u32,
    has_top: bool,
    has_bottom: bool,
    horizontal_rule_rows: Vec<usize>,
}

fn parse_table_columns(spec: &str, context: &ImageContext) -> (Vec<TableColumnSpec>, bool) {
    let chars: Vec<char> = spec.chars().collect();
    let mut position = 0usize;
    let mut columns = Vec::new();
    let mut vertical_rules = false;
    parse_table_columns_chars(
        &chars,
        &mut position,
        context,
        &mut columns,
        &mut vertical_rules,
    );
    (columns, vertical_rules)
}

fn parse_table_columns_chars(
    chars: &[char],
    position: &mut usize,
    context: &ImageContext,
    columns: &mut Vec<TableColumnSpec>,
    vertical_rules: &mut bool,
) {
    while *position < chars.len() {
        let width = ColumnWidth::Weight(1);
        match chars[*position] {
            'l' | 'c' | 'r' | 'X' => {
                let align = match chars[*position] {
                    'c' => Align::Center,
                    'r' => Align::Right,
                    _ => Align::Left,
                };
                columns.push(TableColumnSpec {
                    width,
                    align,
                    vertical: VerticalAlign::Top,
                });
                *position += 1;
            }
            'p' | 'm' | 'b' => {
                let vertical = match chars[*position] {
                    'm' => VerticalAlign::Center,
                    'b' => VerticalAlign::Bottom,
                    _ => VerticalAlign::Top,
                };
                *position += 1;
                skip_whitespace(chars, position);
                let width = if chars.get(*position) == Some(&'{') {
                    take_group(chars, position)
                        .and_then(|value| parse_length(value.trim(), context))
                        .map(ColumnWidth::Twips)
                        .unwrap_or(width)
                } else {
                    width
                };
                columns.push(TableColumnSpec {
                    width,
                    align: Align::Left,
                    vertical,
                });
            }
            '|' => {
                *vertical_rules = true;
                *position += 1;
            }
            '@' | '!' | '>' | '<' => {
                *position += 1;
                skip_whitespace(chars, position);
                if chars.get(*position) == Some(&'{') {
                    let _ = take_group(chars, position);
                }
            }
            '*' => {
                *position += 1;
                skip_whitespace(chars, position);
                let count = take_group(chars, position)
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(256);
                skip_whitespace(chars, position);
                if let Some(inner) = take_group(chars, position) {
                    let inner: Vec<char> = inner.chars().collect();
                    for _ in 0..count {
                        let mut inner_position = 0usize;
                        parse_table_columns_chars(
                            &inner,
                            &mut inner_position,
                            context,
                            columns,
                            vertical_rules,
                        );
                    }
                }
            }
            _ => *position += 1,
        }
    }
}

fn parse_table_alignment(spec: &str) -> Align {
    for character in spec.chars() {
        match character {
            'c' => return Align::Center,
            'r' => return Align::Right,
            'l' | 'p' | 'm' | 'b' | 'X' => return Align::Left,
            _ => {}
        }
    }
    Align::Left
}

fn is_natural_table_spec(spec: &str) -> bool {
    let chars: Vec<char> = spec.chars().collect();
    let mut position = 0usize;
    while position < chars.len() {
        match chars[position] {
            '@' | '!' | '>' | '<' => {
                position += 1;
                skip_whitespace(&chars, &mut position);
                if chars.get(position) == Some(&'{') {
                    let _ = take_group(&chars, &mut position);
                }
            }
            'l' | 'c' | 'r' => return true,
            'p' | 'm' | 'b' | 'X' => return false,
            _ => position += 1,
        }
    }
    false
}

fn is_table_rule_command(name: &str) -> bool {
    matches!(
        name,
        "hline"
            | "toprule"
            | "midrule"
            | "bottomrule"
            | "cline"
            | "cmidrule"
            | "addlinespace"
            | "morecmidrules"
            | "endhead"
            | "endfirsthead"
            | "endfoot"
            | "endlastfoot"
    )
}

fn consume_table_rule_arguments(chars: &[char], position: &mut usize, name: &str) {
    loop {
        skip_whitespace(chars, position);
        if chars.get(*position) == Some(&'(')
            && let Some(end) = chars[*position + 1..].iter().position(|ch| *ch == ')')
        {
            *position += end + 2;
            continue;
        }
        if chars.get(*position) == Some(&'[') {
            let _ = take_optional(chars, position);
            continue;
        }
        break;
    }
    if matches!(name, "cline" | "cmidrule") && chars.get(*position) == Some(&'{') {
        let _ = take_group(chars, position);
    }
}

fn strip_leading_table_rules(text: &str) -> (Vec<String>, String) {
    let chars: Vec<char> = text.chars().collect();
    let mut position = 0usize;
    let mut rules = Vec::new();
    loop {
        skip_whitespace(&chars, &mut position);
        if chars.get(position) != Some(&'\\') {
            break;
        }
        let mut command_position = position + 1;
        let name = parse_command_name(&chars, &mut command_position);
        if !is_table_rule_command(&name) {
            break;
        }
        rules.push(name.clone());
        position = command_position;
        consume_table_rule_arguments(&chars, &mut position, &name);
    }
    (rules, chars[position..].iter().collect())
}

fn strip_table_commands(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::new();
    let mut position = 0usize;
    while position < chars.len() {
        if chars[position] == '\\' {
            let mut command_position = position + 1;
            let name = parse_command_name(&chars, &mut command_position);
            if is_table_rule_command(&name) {
                position = command_position;
                consume_table_rule_arguments(&chars, &mut position, &name);
                continue;
            }
            output.push('\\');
            output.push_str(&name);
            position = command_position;
            continue;
        }
        output.push(chars[position]);
        position += 1;
    }
    output
}

fn strip_color_command(text: &str, command: &str) -> Option<(String, Option<String>, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut position = 0usize;
    skip_whitespace(&chars, &mut position);
    if chars.get(position) != Some(&'\\') {
        return None;
    }
    position += 1;
    let name = parse_command_name(&chars, &mut position);
    if name != command {
        return None;
    }
    let model = take_optional(&chars, &mut position);
    let specification = take_argument(&chars, &mut position)?;
    let rest: String = chars[position..].iter().collect();
    Some((specification, model, rest.trim_start().to_owned()))
}

fn parse_table_data(content: &str) -> TableData {
    let mut rows = Vec::new();
    let mut first_rules = Vec::new();
    let mut between_rules = Vec::new();
    let mut pending_rules = Vec::new();
    for raw_row in split_table_rows(content) {
        let (rules, rest) = strip_leading_table_rules(&raw_row);
        pending_rules.extend(rules);
        if rest.trim().is_empty() {
            continue;
        }
        let rules_before = std::mem::take(&mut pending_rules);
        if rows.is_empty() {
            first_rules = rules_before;
        } else {
            between_rules.push((rows.len(), rules_before));
        }
        rows.push(rest);
    }
    let trailing_rules = pending_rules;
    let has_outer_boundary = |rules: &[String]| {
        rules
            .iter()
            .any(|name| matches!(name.as_str(), "hline" | "toprule" | "bottomrule"))
    };
    let has_top =
        has_outer_boundary(&first_rules) || (!rows.is_empty() && content.contains("\\toprule"));
    let has_bottom = has_outer_boundary(&trailing_rules)
        || (!rows.is_empty() && content.contains("\\bottomrule"));
    let horizontal_rule_rows = between_rules
        .iter()
        .filter_map(|(before, rules)| {
            rules
                .iter()
                .any(|name| matches!(name.as_str(), "hline" | "midrule" | "cmidrule" | "cline"))
                .then_some(*before)
        })
        .collect();
    let header_rows = between_rules
        .iter()
        .find_map(|(before, rules)| {
            rules
                .iter()
                .any(|name| matches!(name.as_str(), "midrule" | "endhead" | "endfirsthead"))
                .then_some(*before as u32)
        })
        .unwrap_or(0);
    TableData {
        rows,
        header_rows,
        has_top,
        has_bottom,
        horizontal_rule_rows,
    }
}

fn parse_raw_table_cell(text: &str) -> TableRawCell {
    if let Some(arguments) = parse_table_command(text, "multicolumn", 3) {
        let span = arguments[0]
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|span| *span > 0)
            .unwrap_or(1);
        let text = strip_table_commands(&arguments[2]);
        return TableRawCell {
            natural_width: span == 1
                && !text.trim().is_empty()
                && is_natural_table_spec(&arguments[1]),
            text,
            span,
            multirow: 0,
            align: Some(parse_table_alignment(&arguments[1])),
        };
    }
    if let Some(arguments) = parse_table_command(text, "multirow", 3) {
        let rows = arguments[0]
            .trim()
            .parse::<i32>()
            .ok()
            .map(i32::unsigned_abs)
            .filter(|rows| *rows > 0)
            .unwrap_or(1);
        let text = strip_table_commands(&arguments[2]);
        return TableRawCell {
            natural_width: rows > 1 && arguments[1].trim() == "*" && !text.trim().is_empty(),
            text,
            span: 1,
            multirow: rows as usize,
            align: None,
        };
    }
    TableRawCell {
        text: strip_table_commands(text),
        span: 1,
        multirow: 0,
        align: None,
        natural_width: false,
    }
}

fn parse_table_command(text: &str, desired: &str, arguments: usize) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut position = 0usize;
    skip_whitespace(&chars, &mut position);
    if chars.get(position) != Some(&'\\') {
        return None;
    }
    position += 1;
    let name = parse_command_name(&chars, &mut position);
    if name != desired {
        return None;
    }
    let mut values = Vec::with_capacity(arguments);
    for _ in 0..arguments {
        loop {
            skip_whitespace(&chars, &mut position);
            if chars.get(position) == Some(&'[') {
                let _ = take_optional(&chars, &mut position);
            } else {
                break;
            }
        }
        skip_whitespace(&chars, &mut position);
        if chars.get(position) != Some(&'{') {
            return None;
        }
        values.push(take_group(&chars, &mut position)?);
    }
    Some(values)
}

fn split_document(text: &str) -> (&str, &str) {
    if let Some(start) = text.find("\\begin{document}") {
        let preamble = &text[..start];
        let rest = &text[start + "\\begin{document}".len()..];
        let body = match rest.find("\\end{document}") {
            Some(end) => &rest[..end],
            None => rest,
        };
        (preamble, body)
    } else {
        ("", text)
    }
}

fn strip_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    let mut verbatim = None::<String>;
    while index < chars.len() {
        if let Some(end) = &verbatim {
            if starts_with_chars(&chars[index..], end) {
                out.push_str(end);
                index += end.chars().count();
                verbatim = None;
                continue;
            }
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if starts_with_chars(&chars[index..], "\\begin{verbatim}") {
            let token = "\\begin{verbatim}";
            out.push_str(token);
            index += token.chars().count();
            verbatim = Some("\\end{verbatim}".to_owned());
            continue;
        }
        if starts_with_chars(&chars[index..], "\\begin{lstlisting}") {
            let token = "\\begin{lstlisting}";
            out.push_str(token);
            index += token.chars().count();
            verbatim = Some("\\end{lstlisting}".to_owned());
            continue;
        }
        if chars[index] == '%' {
            let mut backslashes = 0usize;
            let mut before = index;
            while before > 0 && chars[before - 1] == '\\' {
                backslashes += 1;
                before -= 1;
            }
            if backslashes.is_multiple_of(2) {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

const MAX_INCLUDE_DEPTH: usize = 16;
const MAX_INCLUDED_CHARS: usize = 4_000_000;

struct PreprocessedLatex {
    text: String,
    warnings: Vec<(DiagnosticCode, String)>,
}

#[derive(Default)]
struct IncludeState {
    warnings: Vec<(DiagnosticCode, String)>,
    included_chars: usize,
    stack: Vec<PathBuf>,
}

fn preprocess_latex_includes(text: &str, root_dir: &Path) -> PreprocessedLatex {
    let mut state = IncludeState::default();
    let mut output = String::new();
    let text = strip_comments(text);
    expand_latex_includes(&text, root_dir, 0, &mut state, &mut output);
    PreprocessedLatex {
        text: output,
        warnings: state.warnings,
    }
}

fn expand_latex_includes(
    text: &str,
    current_dir: &Path,
    depth: usize,
    state: &mut IncludeState,
    output: &mut String,
) {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '\\' {
            let start = index;
            let mut position = index + 1;
            let name = parse_command_name(&chars, &mut position);
            match name.as_str() {
                "begin" => {
                    let mut probe = position;
                    skip_whitespace(&chars, &mut probe);
                    if let Some(environment) = take_group(&chars, &mut probe)
                        && matches!(environment.as_str(), "verbatim" | "lstlisting")
                    {
                        let end_token = format!("\\end{{{environment}}}");
                        if let Some(end_start) = find_sequence(&chars, position, &end_token) {
                            let end = end_start + end_token.chars().count();
                            output.extend(chars[start..end].iter().copied());
                            index = end;
                            continue;
                        }
                    }
                }
                "verb" => {
                    let mut probe = position;
                    if chars.get(probe) == Some(&'*') {
                        probe += 1;
                    }
                    if let Some(&delimiter) = chars.get(probe) {
                        probe += 1;
                        if let Some(offset) = chars[probe..]
                            .iter()
                            .position(|character| *character == delimiter)
                        {
                            let end = probe + offset + 1;
                            output.extend(chars[start..end].iter().copied());
                            index = end;
                            continue;
                        }
                    }
                }
                "input" | "include" => {
                    let mut after = position;
                    if let Some(path) = take_include_path(&chars, &mut after, name == "include") {
                        let included = load_include_file(&path, current_dir, depth, state);
                        output.push_str(&included);
                        index = after;
                        continue;
                    }
                }
                "includegraphics" if depth > 0 => {
                    let mut after = position;
                    if chars.get(after) == Some(&'*') {
                        after += 1;
                    }
                    let _ = take_optional(&chars, &mut after);
                    skip_whitespace(&chars, &mut after);
                    let argument_start = after;
                    if let Some(path) = take_argument(&chars, &mut after)
                        && let Some(resolved) = resolve_included_image(current_dir, &path)
                    {
                        let path_text = resolved.to_string_lossy().replace('\\', "/");
                        if !path_text.contains('{')
                            && !path_text.contains('}')
                            && !path_text.contains('%')
                        {
                            output.extend(chars[start..argument_start].iter().copied());
                            output.push('{');
                            output.push_str(&path_text);
                            output.push('}');
                            index = after;
                            continue;
                        }
                    }
                }
                _ => {}
            }
        }
        output.push(chars[index]);
        index += 1;
    }
}

fn take_include_path(chars: &[char], position: &mut usize, require_group: bool) -> Option<String> {
    skip_whitespace(chars, position);
    if chars.get(*position) == Some(&'{') {
        return take_group(chars, position);
    }
    if require_group {
        return None;
    }
    let start = *position;
    while let Some(character) = chars.get(*position) {
        if character.is_whitespace() || matches!(character, '{' | '}' | '\\') {
            break;
        }
        *position += 1;
    }
    (*position > start).then(|| chars[start..*position].iter().collect())
}

fn load_include_file(
    raw_path: &str,
    current_dir: &Path,
    depth: usize,
    state: &mut IncludeState,
) -> String {
    if depth >= MAX_INCLUDE_DEPTH {
        state.warnings.push((
            DiagnosticCode::LimitExceeded,
            format!("LaTeX include depth limit reached for {raw_path}"),
        ));
        return String::new();
    }
    let Some(path) = resolve_include_path(current_dir, raw_path) else {
        state.warnings.push((
            DiagnosticCode::Other,
            format!("LaTeX include file not found: {raw_path}"),
        ));
        return String::new();
    };
    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if state.stack.contains(&canonical) {
        state.warnings.push((
            DiagnosticCode::LimitExceeded,
            format!("recursive LaTeX include skipped: {raw_path}"),
        ));
        return String::new();
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            state.warnings.push((
                DiagnosticCode::Other,
                format!("failed to read LaTeX include {raw_path}: {error}"),
            ));
            return String::new();
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            state.warnings.push((
                DiagnosticCode::Other,
                format!("LaTeX include is not valid UTF-8: {raw_path}"),
            ));
            return String::new();
        }
    };
    let text = normalize_latex_text(&text);
    let raw_character_count = text.chars().count();
    if state.included_chars.saturating_add(raw_character_count) > MAX_INCLUDED_CHARS {
        state.warnings.push((
            DiagnosticCode::LimitExceeded,
            format!("LaTeX include size limit reached for {raw_path}"),
        ));
        return String::new();
    }
    let text = strip_comments(&text);
    state.included_chars += text.chars().count();
    let directory = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| current_dir.to_path_buf());
    state.stack.push(canonical);
    let mut output = String::new();
    expand_latex_includes(&text, &directory, depth + 1, state, &mut output);
    state.stack.pop();
    output
}

fn resolve_include_path(current_dir: &Path, raw_path: &str) -> Option<PathBuf> {
    let raw_path = raw_path.trim();
    if raw_path.is_empty() {
        return None;
    }
    let candidate = Path::new(raw_path);
    let path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        current_dir.join(candidate)
    };
    if path.is_file() {
        return Some(path);
    }
    let mut extended = path.as_os_str().to_os_string();
    extended.push(".tex");
    let extended = PathBuf::from(extended);
    extended.is_file().then_some(extended)
}

fn resolve_included_image(current_dir: &Path, raw_path: &str) -> Option<PathBuf> {
    let raw_path = raw_path.trim();
    if raw_path.is_empty() || raw_path.contains('\\') || raw_path.contains('{') {
        return None;
    }
    let candidate = Path::new(raw_path);
    let path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        current_dir.join(candidate)
    };
    if path.is_file() {
        return Some(std::path::absolute(&path).unwrap_or(path));
    }
    if candidate.extension().is_none() {
        for extension in [
            "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "jp2", "j2k", "pdf", "eps", "svg",
        ] {
            let mut extended = path.as_os_str().to_os_string();
            extended.push(".");
            extended.push(extension);
            let extended = PathBuf::from(extended);
            if extended.is_file() {
                return Some(std::path::absolute(&extended).unwrap_or(extended));
            }
        }
    }
    None
}

fn starts_with_chars(chars: &[char], needle: &str) -> bool {
    let needle: Vec<char> = needle.chars().collect();
    chars.len() >= needle.len() && chars[..needle.len()] == needle
}

fn find_sequence(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    if needle.is_empty() || from > chars.len() {
        return None;
    }
    let last = chars.len().checked_sub(needle.len())?;
    if from > last {
        return None;
    }
    (from..=last).find(|&position| chars[position..position + needle.len()] == needle[..])
}

fn parse_command_name(chars: &[char], position: &mut usize) -> String {
    if *position >= chars.len() {
        return String::new();
    }
    if chars[*position].is_alphabetic() {
        let start = *position;
        while *position < chars.len() && chars[*position].is_alphabetic() {
            *position += 1;
        }
        chars[start..*position].iter().collect()
    } else {
        *position += 1;
        chars[*position - 1].to_string()
    }
}

fn skip_whitespace(chars: &[char], position: &mut usize) {
    while *position < chars.len() && chars[*position].is_whitespace() {
        *position += 1;
    }
}

fn take_argument(chars: &[char], position: &mut usize) -> Option<String> {
    skip_whitespace(chars, position);
    take_group(chars, position).or_else(|| {
        if *position >= chars.len() {
            return None;
        }
        if chars[*position] == '\\' {
            let start = *position;
            *position += 1;
            let _ = parse_command_name(chars, position);
            Some(chars[start..*position].iter().collect())
        } else {
            *position += 1;
            Some(chars[*position - 1].to_string())
        }
    })
}

fn take_font_spec(chars: &[char], position: &mut usize) -> Option<String> {
    let saved = *position;
    let _ = take_optional(chars, position);
    skip_whitespace(chars, position);
    if chars.get(*position) != Some(&'{') {
        *position = saved;
        return None;
    }
    let Some(font) = take_group(chars, position) else {
        *position = saved;
        return None;
    };
    let font = font.trim();
    if font.is_empty() || font.contains('\\') {
        *position = saved;
        return None;
    }
    Some(font.to_owned())
}

/// Font size declared by a standard LaTeX size switch for the current class
/// size.  Values follow the `size10.clo`/`size11.clo`/`size12.clo` tables.
fn opaque_color(r: u8, g: u8, b: u8) -> Rgba {
    Rgba {
        r,
        g,
        b,
        a: 255,
        source: None,
    }
}

fn parse_color_number(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let normalized = if value.starts_with('.') {
        format!("0{value}")
    } else {
        value.to_owned()
    };
    normalized
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

fn parse_color_components(specification: &str, expected: usize) -> Option<Vec<f64>> {
    let comma_separated: Vec<&str> = specification
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    let components: Vec<&str> = if comma_separated.len() == expected {
        comma_separated
    } else {
        specification.split_whitespace().collect()
    };
    if components.len() != expected {
        return None;
    }
    components
        .iter()
        .map(|component| parse_color_number(component))
        .collect()
}

fn parse_color_model(model: &str, specification: &str) -> Option<Rgba> {
    match model.trim() {
        "RGB" => {
            let components = parse_color_components(specification, 3)?;
            Some(opaque_color(
                components[0].clamp(0.0, 255.0).round() as u8,
                components[1].clamp(0.0, 255.0).round() as u8,
                components[2].clamp(0.0, 255.0).round() as u8,
            ))
        }
        "rgb" => {
            let components = parse_color_components(specification, 3)?;
            Some(opaque_color(
                (components[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (components[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (components[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            ))
        }
        "gray" => {
            let components = parse_color_components(specification, 1)?;
            let channel = (components[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            Some(opaque_color(channel, channel, channel))
        }
        "cmyk" => {
            let components = parse_color_components(specification, 4)?;
            let c = components[0].clamp(0.0, 1.0);
            let m = components[1].clamp(0.0, 1.0);
            let y = components[2].clamp(0.0, 1.0);
            let k = components[3].clamp(0.0, 1.0);
            Some(opaque_color(
                ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
                ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
                ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
            ))
        }
        "HTML" => {
            let specification = specification.trim().trim_start_matches('#');
            if !specification.is_ascii() {
                return None;
            }
            let bytes = specification.as_bytes();
            let (r, g, b) = if bytes.len() == 6 {
                (
                    u8::from_str_radix(&specification[0..2], 16).ok()?,
                    u8::from_str_radix(&specification[2..4], 16).ok()?,
                    u8::from_str_radix(&specification[4..6], 16).ok()?,
                )
            } else if bytes.len() == 3 {
                (
                    u8::from_str_radix(&specification[0..1], 16).ok()? * 17,
                    u8::from_str_radix(&specification[1..2], 16).ok()? * 17,
                    u8::from_str_radix(&specification[2..3], 16).ok()? * 17,
                )
            } else {
                return None;
            };
            Some(opaque_color(r, g, b))
        }
        _ => None,
    }
}

fn named_color(name: &str) -> Option<Rgba> {
    let name = name.trim().to_ascii_lowercase();
    Some(match name.as_str() {
        "black" => opaque_color(0, 0, 0),
        "white" => opaque_color(255, 255, 255),
        "red" => opaque_color(255, 0, 0),
        "green" => opaque_color(0, 255, 0),
        "blue" => opaque_color(0, 0, 255),
        "cyan" => opaque_color(0, 255, 255),
        "magenta" => opaque_color(255, 0, 255),
        "yellow" => opaque_color(255, 255, 0),
        "gray" | "grey" => opaque_color(128, 128, 128),
        "darkgray" | "darkgrey" => opaque_color(77, 77, 77),
        "lightgray" | "lightgrey" => opaque_color(204, 204, 204),
        "brown" => opaque_color(191, 128, 64),
        "lime" => opaque_color(191, 255, 0),
        "olive" => opaque_color(128, 128, 0),
        "orange" => opaque_color(255, 128, 0),
        "pink" => opaque_color(255, 191, 191),
        "purple" => opaque_color(191, 0, 64),
        "teal" => opaque_color(0, 128, 128),
        "violet" => opaque_color(128, 0, 128),
        "gainsboro" => opaque_color(220, 220, 220),
        "lightcoral" => opaque_color(240, 128, 128),
        "turquoise" => opaque_color(64, 224, 208),
        "darkslategray" | "darkslategrey" => opaque_color(47, 79, 79),
        "navy" | "navyblue" => opaque_color(0, 0, 128),
        "saddlebrown" => opaque_color(139, 69, 19),
        _ => return None,
    })
}

fn resolve_color_name(colors: &HashMap<String, Rgba>, name: &str) -> Option<Rgba> {
    colors.get(name).cloned().or_else(|| named_color(name))
}

fn mix_colors(first: &Rgba, second: &Rgba, first_weight: f64) -> Rgba {
    let weight = first_weight.clamp(0.0, 1.0);
    let mix = |first: u8, second: u8| -> u8 {
        (f64::from(first) * weight + f64::from(second) * (1.0 - weight)).round() as u8
    };
    opaque_color(
        mix(first.r, second.r),
        mix(first.g, second.g),
        mix(first.b, second.b),
    )
}

fn parse_color_percent(value: &str) -> Option<f64> {
    let percent = parse_color_number(value)?;
    Some((percent / 100.0).clamp(0.0, 1.0))
}

fn resolve_color_expression(colors: &HashMap<String, Rgba>, expression: &str) -> Option<Rgba> {
    let expression = expression.trim();
    if expression.is_empty() {
        return None;
    }
    let parts: Vec<&str> = expression.split('!').map(str::trim).collect();
    match parts.as_slice() {
        [name] => resolve_color_name(colors, name),
        [name, percent] => {
            let base = resolve_color_name(colors, name)?;
            let weight = parse_color_percent(percent)?;
            Some(mix_colors(&base, &opaque_color(255, 255, 255), weight))
        }
        [first, percent, second] => {
            let first = resolve_color_name(colors, first)?;
            let second = resolve_color_name(colors, second)?;
            let weight = parse_color_percent(percent)?;
            Some(mix_colors(&first, &second, weight))
        }
        _ => None,
    }
}

fn font_size_command_pt(command: &str, body_size: f64) -> Option<f64> {
    let size_class = if body_size <= 10.5 {
        10
    } else if body_size <= 11.5 {
        11
    } else {
        12
    };
    let size = match command {
        "tiny" => match size_class {
            10 => 5.0,
            _ => 6.0,
        },
        "scriptsize" => match size_class {
            10 => 7.0,
            _ => 8.0,
        },
        "footnotesize" => match size_class {
            10 => 8.0,
            11 => 9.0,
            _ => 10.0,
        },
        "small" => match size_class {
            10 => 9.0,
            11 => 10.0,
            _ => 11.0,
        },
        "normalsize" => body_size,
        "large" => match size_class {
            10 | 11 => 12.0,
            _ => 14.4,
        },
        "Large" => match size_class {
            10 | 11 => 14.4,
            _ => 17.28,
        },
        "LARGE" => match size_class {
            10 | 11 => 17.28,
            _ => 20.74,
        },
        "huge" => match size_class {
            10 | 11 => 20.74,
            _ => 24.88,
        },
        "Huge" => 24.88,
        _ => return None,
    };
    Some(size)
}

fn heading_size_pt(level: u8, body_size: f64, uses_chapters: bool) -> f64 {
    let size_class = if body_size <= 10.5 {
        10
    } else if body_size <= 11.5 {
        11
    } else {
        12
    };
    let large = match size_class {
        10 | 11 => 12.0,
        _ => 14.4,
    };
    let large_upper = match size_class {
        10 | 11 => 14.4,
        _ => 17.28,
    };
    let huge = match size_class {
        10 | 11 => 20.74,
        _ => 24.88,
    };
    if uses_chapters {
        match level {
            1 => huge,
            2 => large_upper,
            3 => large,
            _ => body_size,
        }
    } else {
        match level {
            1 => large_upper,
            2 => large,
            _ => body_size,
        }
    }
}

/// Standard LaTeX class paragraph indent: 1em in two columns, otherwise
/// 15pt/17pt/1.5em for 10/11/12pt body text.
fn class_paragraph_indent(font_size_pt: f64, two_column: bool) -> Twips {
    if two_column {
        return Twips::from_pt(font_size_pt);
    }
    let indent = if font_size_pt <= 10.5 {
        15.0
    } else if font_size_pt <= 11.5 {
        17.0
    } else {
        font_size_pt * 1.5
    };
    Twips::from_pt(indent)
}

fn body_baseline_skip_pt(body_size: f64) -> f64 {
    if body_size <= 10.5 {
        12.0
    } else if body_size <= 11.5 {
        13.6
    } else {
        14.5
    }
}

fn title_size_pt(body_size: f64) -> f64 {
    if body_size <= 11.5 { 17.28 } else { 20.74 }
}

fn title_detail_size_pt(body_size: f64) -> f64 {
    if body_size <= 11.5 { 12.0 } else { 14.4 }
}

#[cfg(not(target_arch = "wasm32"))]
fn current_latex_date() -> Option<String> {
    const MONTHS: [&str; 12] = [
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
    ];
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let days = i64::try_from(seconds / 86_400).ok()?;
    let (year, month, day) = civil_from_days(days);
    let month_index = usize::try_from(month.saturating_sub(1)).ok()?;
    Some(format!("{} {}, {}", MONTHS.get(month_index)?, day, year))
}

#[cfg(target_arch = "wasm32")]
fn current_latex_date() -> Option<String> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn civil_from_days(days_since_unix_epoch: i64) -> (i32, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 {
        month_part + 3
    } else {
        month_part - 9
    };
    let year = year + i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

fn take_group(chars: &[char], position: &mut usize) -> Option<String> {
    if chars.get(*position) != Some(&'{') {
        return None;
    }
    let start = *position + 1;
    let mut depth = 1usize;
    *position += 1;
    while *position < chars.len() {
        match chars[*position] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let inner = chars[start..*position].iter().collect();
                    *position += 1;
                    return Some(inner);
                }
            }
            _ => {}
        }
        *position += 1;
    }
    None
}

fn take_optional(chars: &[char], position: &mut usize) -> Option<String> {
    let saved = *position;
    while *position < chars.len() && chars[*position].is_whitespace() {
        *position += 1;
    }
    if chars.get(*position) != Some(&'[') {
        *position = saved;
        return None;
    }
    let start = *position + 1;
    let mut depth = 0usize;
    *position += 1;
    while *position < chars.len() {
        match chars[*position] {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    let inner = chars[start..*position].iter().collect();
                    *position += 1;
                    return Some(inner);
                }
                depth -= 1;
            }
            _ => {}
        }
        *position += 1;
    }
    None
}

fn take_until_sequence(
    chars: &[char],
    mut position: usize,
    closer: &str,
) -> Option<(String, usize)> {
    let closer: Vec<char> = closer.chars().collect();
    let start = position;
    while position + closer.len() <= chars.len() {
        if chars[position..position + closer.len()] == closer[..] {
            let mut backslashes = 0usize;
            let mut before = position;
            while before > start && chars[before - 1] == '\\' {
                backslashes += 1;
                before -= 1;
            }
            if closer.first() != Some(&'$') || backslashes.is_multiple_of(2) {
                let source = chars[start..position].iter().collect();
                return Some((source, position + closer.len()));
            }
        }
        position += 1;
    }
    None
}

fn parse_macro_definition(chars: &[char], position: &mut usize) -> Option<(String, Macro)> {
    let name_argument = take_argument(chars, position)?;
    let name = name_argument.trim().trim_start_matches('\\').to_owned();
    if name.is_empty() {
        return None;
    }
    let mut args = 0usize;
    let mut default = None;
    skip_whitespace(chars, position);
    if chars.get(*position) == Some(&'[') {
        let segment = take_optional(chars, position)?;
        args = segment.trim().parse().ok()?;
    }
    skip_whitespace(chars, position);
    if chars.get(*position) == Some(&'[') {
        default = take_optional(chars, position);
    }
    let body = take_argument(chars, position)?;
    Some((
        name,
        Macro {
            args,
            default,
            body,
        },
    ))
}

const MAX_EXPAND_DEPTH: usize = 32;
const MAX_EXPANDED_CHARS: usize = 4_000_000;

fn expand_macros(text: &str, macros: &HashMap<String, Macro>) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut truncated = false;
    expand_range(&chars, 0, macros, &mut out, 0, &mut truncated);
    (out, truncated)
}

fn expand_range(
    chars: &[char],
    mut position: usize,
    macros: &HashMap<String, Macro>,
    out: &mut String,
    depth: usize,
    truncated: &mut bool,
) -> usize {
    'outer: while position < chars.len() {
        if out.len() > MAX_EXPANDED_CHARS {
            *truncated = true;
            break;
        }
        for environment in ["verbatim", "lstlisting"] {
            let start = format!("\\begin{{{environment}}}");
            if starts_with_chars(&chars[position..], &start) {
                let end = format!("\\end{{{environment}}}");
                let after_start = position + start.chars().count();
                if let Some(end_position) = find_sequence(chars, after_start, &end) {
                    let after_end = end_position + end.chars().count();
                    out.extend(chars[position..after_end].iter());
                    position = after_end;
                    continue 'outer;
                }
            }
        }
        if chars[position] == '\\' {
            let saved = position;
            position += 1;
            let name = parse_command_name(chars, &mut position);
            if let Some(definition) = macros.get(&name) {
                let mut arguments = Vec::new();
                let mut cursor = position;
                let mut ok = true;
                for argument_index in 0..definition.args {
                    if argument_index == 0
                        && let Some(default) = &definition.default
                    {
                        let mut lookahead = cursor;
                        while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                            lookahead += 1;
                        }
                        if chars.get(lookahead) == Some(&'[') {
                            cursor = lookahead;
                            if let Some(value) = take_optional(chars, &mut cursor) {
                                arguments.push(value);
                            } else {
                                arguments.push(default.clone());
                            }
                        } else {
                            arguments.push(default.clone());
                        }
                    } else if let Some(argument) = take_argument(chars, &mut cursor) {
                        arguments.push(argument);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok && depth < MAX_EXPAND_DEPTH {
                    position = cursor;
                    let substituted = substitute_arguments(&definition.body, &arguments);
                    let expanded_chars: Vec<char> = substituted.chars().collect();
                    let mut inner_position = 0usize;
                    inner_position = expand_range(
                        &expanded_chars,
                        inner_position,
                        macros,
                        out,
                        depth + 1,
                        truncated,
                    );
                    let _ = inner_position;
                    continue;
                }
                position = saved + 1 + name.chars().count();
            }
            out.push('\\');
            out.push_str(&name);
            continue;
        }
        out.push(chars[position]);
        position += 1;
    }
    position
}

fn substitute_arguments(body: &str, arguments: &[String]) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '#' && index + 1 < chars.len() {
            if chars[index + 1] == '#' {
                out.push('#');
                index += 2;
                continue;
            }
            if let Some(digit) = chars[index + 1].to_digit(10)
                && digit > 0
                && let Some(argument) = arguments.get((digit - 1) as usize)
            {
                out.push_str(argument);
                index += 2;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn flush_text(runs: &mut Vec<Inline>, buffer: &mut String, style: &TextStyle, small_caps: bool) {
    if buffer.is_empty() {
        return;
    }
    let text = std::mem::take(buffer);
    if !small_caps {
        runs.push(Inline::Text(TextRun::new(text, style.clone())));
        return;
    }
    fn push_chunk(runs: &mut Vec<Inline>, text: String, style: &TextStyle, small: bool) {
        if text.is_empty() {
            return;
        }
        let mut style = style.clone();
        if small {
            style.size = Twips::from_pt(style.size.to_pt() * 0.8);
        }
        runs.push(Inline::Text(TextRun::new(text, style)));
    }
    let mut chunk = String::new();
    let mut chunk_is_small = false;
    for character in text.chars() {
        let is_small = character.is_lowercase();
        if chunk.is_empty() {
            chunk_is_small = is_small;
        } else if chunk_is_small != is_small {
            push_chunk(runs, std::mem::take(&mut chunk), style, chunk_is_small);
            chunk_is_small = is_small;
        }
        if is_small {
            chunk.extend(character.to_uppercase());
        } else {
            chunk.push(character);
        }
    }
    push_chunk(runs, chunk, style, chunk_is_small);
}

fn trim_inlines(runs: &mut Vec<Inline>) {
    if let Some(Inline::Text(first)) = runs.first_mut() {
        first.text = first.text.trim_start().to_owned();
    }
    if let Some(Inline::Text(last)) = runs.last_mut() {
        last.text = last.text.trim_end().to_owned();
    }
    runs.retain(|inline| !matches!(inline, Inline::Text(run) if run.text.is_empty()));
}

fn plain_text(runs: &[Inline]) -> String {
    let mut text = String::new();
    for inline in runs {
        match inline {
            Inline::Text(run) => text.push_str(&run.text),
            Inline::Link(link) => text.push_str(&plain_text(&link.runs)),
            Inline::Math(math) => text.push_str(&math.source),
            _ => {}
        }
    }
    text
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::civil_from_days;

    #[test]
    fn converts_epoch_days_to_civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_453), (2025, 12, 31));
    }
}
