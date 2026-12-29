//! Flow document model (Flow IR).
//!
//! Flow IR describes only semantics and styles, without absolute coordinates. Lengths
//! are uniformly in twips; the layout stage converts them to millimeters and computes
//! pagination. The DOCX adapter and the authoring API both build this model directly.

use std::sync::Arc;

use crate::asset::AssetId;
use crate::geometry::Point;
use crate::meta::{AttachmentInfo, Metadata};
use crate::paint::Rgba;
use crate::units::Twips;

/// A flow document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlowDocument {
    /// Document metadata.
    pub metadata: Metadata,
    /// Named style sheet.
    pub styles: StyleSheet,
    /// Section list; there should be at least one section.
    pub sections: Vec<Section>,
    /// Document-level resources such as images.
    pub resources: crate::asset::ResourceStore,
    /// Attachments.
    pub attachments: Vec<Attachment>,
    /// Footnotes and endnotes.
    pub notes: Vec<Note>,
    /// Diagnostics produced during import or construction.
    pub report: crate::meta::Report,
}

impl FlowDocument {
    /// Create a document with a default A4 section.
    pub fn new(metadata: Metadata) -> Self {
        Self {
            metadata,
            styles: StyleSheet::default(),
            sections: vec![Section::default()],
            resources: crate::asset::ResourceStore::new(),
            attachments: Vec::new(),
            notes: Vec::new(),
            report: crate::meta::Report::new(),
        }
    }

    /// Append a block to the last section; create a default section if there is none.
    pub fn push(&mut self, block: Block) {
        if self.sections.is_empty() {
            self.sections.push(Section::default());
        }
        if let Some(section) = self.sections.last_mut() {
            section.blocks.push(block);
        }
    }

    /// Mutable access to the current section.
    pub fn current_section_mut(&mut self) -> &mut Section {
        if self.sections.is_empty() {
            self.sections.push(Section::default());
        }
        let index = self.sections.len() - 1;
        &mut self.sections[index]
    }
}

/// A section.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    /// Page setup.
    pub setup: PageSetup,
    /// How this section starts relative to the preceding section.
    pub start: SectionStart,
    /// Headers.
    pub headers: HeaderFooterSet,
    /// Footers.
    pub footers: HeaderFooterSet,
    /// Body blocks.
    pub blocks: Vec<Block>,
}

impl Section {
    /// Create an empty section.
    pub fn new(setup: PageSetup) -> Self {
        Self {
            setup,
            start: SectionStart::default(),
            headers: HeaderFooterSet::default(),
            footers: HeaderFooterSet::default(),
            blocks: Vec::new(),
        }
    }
}

/// How a section starts relative to the preceding section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SectionStart {
    /// On a new page (Word `nextPage`).
    #[default]
    NextPage,
    /// Immediately after the preceding section (Word `continuous`).
    Continuous,
    /// On the next even page (`evenPage`).
    EvenPage,
    /// On the next odd page (`oddPage`).
    OddPage,
    /// In the next column (`nextColumn`).
    NextColumn,
}

impl Default for Section {
    fn default() -> Self {
        Self::new(PageSetup::default())
    }
}

/// Page-number format of a section (`w:pgNumType/@w:fmt`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PageNumberFormat {
    /// Decimal numerals.
    #[default]
    Decimal,
    /// Uppercase Roman numerals.
    UpperRoman,
    /// Lowercase Roman numerals.
    LowerRoman,
    /// Uppercase letters.
    UpperLetter,
    /// Lowercase letters.
    LowerLetter,
    /// Ordinal numerals (`1st`, `2nd`).
    Ordinal,
    /// Cardinal words.
    CardinalText,
    /// Ordinal words.
    OrdinalText,
    /// Hexadecimal.
    Hex,
    /// Chicago-style numerals.
    Chicago,
    /// Decimal numerals padded to two digits.
    DecimalZero,
    /// Ideographs with Arabic digits.
    IdeographDigital,
    /// Japanese counting.
    JapaneseCounting,
    /// Aiueo syllabary.
    Aiueo,
    /// Iroha syllabary.
    Iroha,
    /// Full-width decimal numerals.
    DecimalFullWidth,
    /// Half-width decimal numerals.
    DecimalHalfWidth,
}

impl PageNumberFormat {
    /// OOXML `w:fmt` spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decimal => "decimal",
            Self::UpperRoman => "upperRoman",
            Self::LowerRoman => "lowerRoman",
            Self::UpperLetter => "upperLetter",
            Self::LowerLetter => "lowerLetter",
            Self::Ordinal => "ordinal",
            Self::CardinalText => "cardinalText",
            Self::OrdinalText => "ordinalText",
            Self::Hex => "hex",
            Self::Chicago => "chicago",
            Self::DecimalZero => "decimalZero",
            Self::IdeographDigital => "ideographDigital",
            Self::JapaneseCounting => "japaneseCounting",
            Self::Aiueo => "aiueo",
            Self::Iroha => "iroha",
            Self::DecimalFullWidth => "decimalFullWidth",
            Self::DecimalHalfWidth => "decimalHalfWidth",
        }
    }

    /// Parse an OOXML `w:fmt` spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "decimal" => Self::Decimal,
            "upperRoman" => Self::UpperRoman,
            "lowerRoman" => Self::LowerRoman,
            "upperLetter" => Self::UpperLetter,
            "lowerLetter" => Self::LowerLetter,
            "ordinal" => Self::Ordinal,
            "cardinalText" => Self::CardinalText,
            "ordinalText" => Self::OrdinalText,
            "hex" => Self::Hex,
            "chicago" => Self::Chicago,
            "decimalZero" => Self::DecimalZero,
            "ideographDigital" => Self::IdeographDigital,
            "japaneseCounting" => Self::JapaneseCounting,
            "aiueo" => Self::Aiueo,
            "iroha" => Self::Iroha,
            "decimalFullWidth" => Self::DecimalFullWidth,
            "decimalHalfWidth" => Self::DecimalHalfWidth,
            _ => return None,
        })
    }
}

/// Vertical alignment of the section body (`w:vAlign`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SectionVerticalAlignment {
    /// Top of the page.
    #[default]
    Top,
    /// Center of the page.
    Center,
    /// Bottom of the page.
    Bottom,
    /// Justified between top and bottom.
    Both,
}

impl SectionVerticalAlignment {
    /// OOXML `w:val` spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Center => "center",
            Self::Bottom => "bottom",
            Self::Both => "both",
        }
    }

    /// Parse an OOXML `w:val` spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "top" => Self::Top,
            "center" => Self::Center,
            "bottom" => Self::Bottom,
            "both" => Self::Both,
            _ => return None,
        })
    }
}

/// When line numbering restarts (`w:lnNumType/@w:restart`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LineNumberRestart {
    /// Restart every page.
    NewPage,
    /// Restart every section.
    NewSection,
    /// Continuous numbering.
    #[default]
    Continuous,
}

impl LineNumberRestart {
    /// OOXML `w:restart` spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NewPage => "newPage",
            Self::NewSection => "newSection",
            Self::Continuous => "continuous",
        }
    }

    /// Parse an OOXML `w:restart` spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "newPage" => Self::NewPage,
            "newSection" => Self::NewSection,
            "continuous" => Self::Continuous,
            _ => return None,
        })
    }
}

/// Line-numbering settings (`w:lnNumType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineNumbering {
    /// First line number.
    pub start: u32,
    /// Number every N lines.
    pub increment: u32,
    /// Distance from the text; `None` omits `w:distance`.
    pub distance: Option<Twips>,
    /// Restart rule.
    pub restart: LineNumberRestart,
}

impl Default for LineNumbering {
    fn default() -> Self {
        Self {
            start: 1,
            increment: 1,
            distance: None,
            restart: LineNumberRestart::Continuous,
        }
    }
}

/// Page setup, in twips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageSetup {
    /// Page width.
    pub width: Twips,
    /// Page height.
    pub height: Twips,
    /// Page margins.
    pub margins: Margins,
    /// Distance from the header to the top edge of the page.
    pub header_distance: Twips,
    /// Distance from the footer to the bottom edge of the page.
    pub footer_distance: Twips,
    /// Number of columns; 1 means a single column.
    pub columns: u16,
    /// Spacing between columns.
    pub column_gap: Twips,
    /// Whether the first page uses a distinct first-page header/footer (`w:titlePg`).
    pub title_page: bool,
    /// Whether odd/even page headers and footers are distinct (`w:evenAndOddHeaders`).
    pub even_and_odd_headers: bool,
    /// Page-number format (`w:pgNumType/@w:fmt`).
    pub page_number_format: PageNumberFormat,
    /// Page-number start (`w:pgNumType/@w:start`).
    pub page_number_start: Option<u32>,
    /// Vertical alignment of the section body (`w:vAlign`).
    pub vertical_alignment: SectionVerticalAlignment,
    /// Line-numbering settings (`w:lnNumType`).
    pub line_numbering: Option<LineNumbering>,
}

impl PageSetup {
    /// A4 page with 1-inch margins.
    pub fn a4() -> Self {
        Self {
            width: Twips(11906),
            height: Twips(16838),
            margins: Margins::uniform(Twips(1440)),
            header_distance: Twips(720),
            footer_distance: Twips(720),
            columns: 1,
            column_gap: Twips::from_mm(8.0),
            title_page: false,
            even_and_odd_headers: false,
            page_number_format: PageNumberFormat::Decimal,
            page_number_start: None,
            vertical_alignment: SectionVerticalAlignment::Top,
            line_numbering: None,
        }
    }
}

impl Default for PageSetup {
    fn default() -> Self {
        Self::a4()
    }
}

/// Margins for all four sides, in twips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Margins {
    /// Top margin.
    pub top: Twips,
    /// Right margin.
    pub right: Twips,
    /// Bottom margin.
    pub bottom: Twips,
    /// Left margin.
    pub left: Twips,
}

impl Margins {
    /// Use the same margin on all four sides.
    pub const fn uniform(value: Twips) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }
}

/// Default, first-page, and even-page headers and footers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeaderFooterSet {
    /// Default header or footer.
    pub default: Option<HeaderFooter>,
    /// First-page header or footer.
    pub first: Option<HeaderFooter>,
    /// Even-page header or footer.
    pub even: Option<HeaderFooter>,
}

/// The header or footer content of one page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeaderFooter {
    /// Content blocks.
    pub blocks: Vec<Block>,
}

/// A block in a flow document.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Block {
    /// A paragraph.
    Paragraph(Paragraph),
    /// A table.
    Table(Table),
    /// A block-level image.
    Image(ImageBlock),
    /// A horizontal row of fixed-width cells.
    Row(RowBlock),
    /// A local multi-column region: its blocks flow through a fixed number of
    /// equal-width columns.
    Columns(ColumnsBlock),
    /// An automatic table of contents.
    Toc(TocBlock),
    /// A page break.
    PageBreak,
    /// A floating object: detached from the body flow and positioned by page coordinates.
    Floating(Box<FloatingObject>),
}

/// A local multi-column region.
///
/// Unlike [`PageSetup::columns`], which applies to a whole section, this block
/// changes the column count only for its own content and returns to the
/// surrounding flow below the region.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnsBlock {
    /// Number of equal-width columns; values below one are treated as one.
    pub columns: u16,
    /// Gap between adjacent columns.
    pub column_gap: Twips,
    /// Whether the final page balances the columns instead of filling them to
    /// the bottom in order.
    pub balanced: bool,
    /// Content flowed through the columns.
    pub blocks: Vec<Block>,
}

/// A horizontal group of cells that share one row.
///
/// Rows are the block-level counterpart of table rows and are used for layouts such as
/// side-by-side LaTeX subfigures. A row is purely a grouping container: it has no borders,
/// padding, or header semantics. The caller chooses the cell widths and the gap between
/// adjacent cells.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowBlock {
    /// Cells laid out from left to right.
    pub cells: Vec<RowCell>,
    /// Gap between adjacent cells.
    pub gap: Twips,
    /// Horizontal alignment of the row within the available text width.
    pub alignment: Align,
}

impl RowBlock {
    /// Create a row with no gap, aligned to the left edge of the text area.
    pub fn new(cells: Vec<RowCell>) -> Self {
        Self {
            cells,
            gap: Twips::ZERO,
            alignment: Align::Left,
        }
    }

    /// Lower this row to a single-row, borderless table.
    ///
    /// This is the shared fallback for layout backends and writers that can represent
    /// arbitrary block groups only through tables. The table has fixed column widths, no
    /// padding or borders, and one row that cannot split across pages.
    pub fn to_table(&self) -> Table {
        let mut table = Table::new(Vec::new());
        table.cell_padding = Margins::uniform(Twips::ZERO);
        table.alignment = match self.alignment {
            Align::Center => Align::Center,
            Align::Right => Align::Right,
            _ => Align::Left,
        };
        let mut row = Row::new(Vec::new());
        let mut total_width = Twips::ZERO;
        for (index, cell) in self.cells.iter().enumerate() {
            if index > 0 && self.gap > Twips::ZERO {
                table.columns.push(Column {
                    width: ColumnWidth::Twips(self.gap),
                });
                row.cells.push(Cell::new(Vec::new()));
                total_width = total_width + self.gap;
            }
            table.columns.push(Column {
                width: ColumnWidth::Twips(cell.width),
            });
            let mut target = Cell::new(cell.blocks.clone());
            target.vertical_align = cell.vertical_align;
            row.cells.push(target);
            total_width = total_width + cell.width;
        }
        if !row.cells.is_empty() {
            row.cant_split = true;
            table.rows.push(row);
            table.width = TableWidth::Twips(total_width);
        }
        table
    }
}

/// One cell in a [`RowBlock`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowCell {
    /// Fixed width of the cell.
    pub width: Twips,
    /// Cell content.
    pub blocks: Vec<Block>,
    /// Vertical alignment of the cell content.
    pub vertical_align: VerticalAlign,
}

impl RowCell {
    /// Create a top-aligned cell with the given fixed width.
    pub fn new(width: Twips, blocks: Vec<Block>) -> Self {
        Self {
            width,
            blocks,
            vertical_align: VerticalAlign::Top,
        }
    }
}

/// The text wrapping mode of a floating object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WrapMode {
    /// No wrapping: body text flows as usual and the object overlaps it.
    #[default]
    None,
    /// Top and bottom: body text flows above and below the object.
    TopBottom,
    /// Square: paragraphs overlapping the object make way to one side of it (the whole paragraph moves aside, without line-by-line wrapping).
    Square,
}

/// The reference basis for the position of a floating object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PositionFrom {
    /// Relative to the top-left corner of the page.
    Page,
    /// Relative to the top-left corner of the text area (body region).
    #[default]
    Margin,
    /// Relative to the top-left corner of the current column (identical to the text area for a single column).
    Column,
    /// Relative to the anchoring paragraph's top-left corner.
    Paragraph,
}

/// A floating object.
#[derive(Clone, Debug, PartialEq)]
pub struct FloatingObject {
    /// Top-left position, in millimeters.
    pub position: Point,
    /// Reference basis for the horizontal/vertical position.
    pub position_from: (PositionFrom, PositionFrom),
    /// Width; `None` means span the whole text area.
    pub width: Option<Twips>,
    /// Content.
    pub block: Box<Block>,
    /// Wrapping mode.
    pub wrap: WrapMode,
    /// Horizontal alignment inside the reference area (`wp:align`).
    ///
    /// Word anchors an image either with an explicit offset or with an alignment; when this is
    /// set the offset is ignored and the object is pulled to that edge of its reference area.
    pub align: Option<Align>,
    /// Draw behind body text (`wp:anchor/@behindDoc`).
    pub behind_text: bool,
    /// Distance the body text keeps from the object, in millimetres: left, right, top, bottom
    /// (`wp:anchor/@distL`, `distR`, `distT`, `distB`). Wrapping already leaves the object out, but
    /// Word also reserves this gap, and without it the text touches the picture.
    pub text_distance: (f64, f64, f64, f64),
}

impl FloatingObject {
    /// Create a floating object (position relative to the top-left corner of the text area).
    pub fn new(position: Point, block: Block) -> Self {
        Self {
            position,
            position_from: (PositionFrom::Margin, PositionFrom::Margin),
            width: None,
            block: Box::new(block),
            wrap: WrapMode::None,
            align: None,
            behind_text: false,
            text_distance: (0.0, 0.0, 0.0, 0.0),
        }
    }
}

/// A paragraph.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Paragraph {
    /// Paragraph style.
    pub style: ParaStyle,
    /// Inline content.
    pub runs: Vec<Inline>,
    /// Heading level; when `Some`, the paragraph enters the table of contents and outline.
    pub heading_level: Option<u8>,
    /// Optional anchor.
    pub anchor: Option<crate::asset::AnchorId>,
    /// Character style of the paragraph mark. An empty paragraph still occupies a line, and
    /// that line is the height of the mark, which has no run to take its style from.
    pub mark: Option<TextStyle>,
    /// Optional native list numbering reference.
    pub numbering: Option<ParagraphNumbering>,
}

impl Paragraph {
    /// Create an empty paragraph.
    pub fn new(style: ParaStyle) -> Self {
        Self {
            style,
            runs: Vec::new(),
            heading_level: None,
            anchor: None,
            mark: None,
            numbering: None,
        }
    }

    /// Create a paragraph with a single text run.
    pub fn plain(text: impl Into<String>, style: TextStyle) -> Self {
        Self {
            style: ParaStyle::default(),
            runs: vec![Inline::Text(TextRun::new(text, style))],
            heading_level: None,
            anchor: None,
            mark: None,
            numbering: None,
        }
    }
}

/// Marker format of a list numbering level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ListMarkerFormat {
    /// Decimal numbering (`1, 2, 3`).
    #[default]
    Decimal,
    /// Bullet symbols.
    Bullet,
    /// Lowercase letters.
    LowerLetter,
    /// Uppercase letters.
    UpperLetter,
    /// Lowercase Roman numerals.
    LowerRoman,
    /// Uppercase Roman numerals.
    UpperRoman,
    /// No visible marker.
    None,
}

/// One level of a list numbering definition.
#[derive(Clone, Debug, PartialEq)]
pub struct ListLevel {
    /// Marker format.
    pub format: ListMarkerFormat,
    /// Marker template, such as `%1.` or `•`.
    pub text: String,
    /// First number shown at this level.
    pub start: u32,
    /// Left indent in twips.
    pub left: Option<Twips>,
    /// Hanging indent in twips.
    pub hanging: Option<Twips>,
    /// Marker run properties.
    pub style: Option<TextStyle>,
    /// Picture-bullet image resource, when this level uses an image bullet.
    pub picture: Option<AssetId>,
    /// When this level restarts.
    pub restart: ListRestart,
}

/// When a list numbering level restarts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListRestart {
    /// Restart whenever a higher level is used (Word's default).
    #[default]
    Default,
    /// Never restart automatically.
    Never,
    /// Restart when the level at or above this zero-based level is used.
    At(u8),
}

impl Default for ListLevel {
    fn default() -> Self {
        Self {
            format: ListMarkerFormat::Decimal,
            text: "%1.".to_owned(),
            start: 1,
            left: None,
            hanging: None,
            style: None,
            picture: None,
            restart: ListRestart::Default,
        }
    }
}

/// One per-instance numbering level override.
#[derive(Clone, Debug, PartialEq)]
pub struct NumberingLevelOverride {
    /// Zero-based level being overridden.
    pub level: u8,
    /// Replacement start value (`w:startOverride`), when present.
    pub start: Option<u32>,
    /// Replacement level definition (`w:lvl` inside `w:lvlOverride`), when present.
    pub replacement: Option<ListLevel>,
}

/// A list numbering definition shared by paragraphs with the same `num_id`.
#[derive(Clone, Debug, PartialEq)]
pub struct NumberingDefinition {
    /// Numbering instance ID (`w:numId`).
    pub id: u32,
    /// Resolved levels in ascending order; index 0 is the outermost level.
    pub levels: Vec<ListLevel>,
    /// Base levels from the referenced `w:abstractNum`, used when `overrides` is
    /// non-empty so the original `w:lvlOverride` structure can be written back.
    pub base_levels: Vec<ListLevel>,
    /// Per-instance level overrides from `w:num`, sorted by level.
    pub overrides: Vec<NumberingLevelOverride>,
}

/// A paragraph's reference to a native list numbering definition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParagraphNumbering {
    /// Numbering definition ID (`w:numId`).
    pub num_id: u32,
    /// Zero-based level (`w:ilvl`).
    pub level: u8,
    /// Marker text a reader may have inserted into the paragraph runs for layout.
    ///
    /// When this is present, the DOCX writer removes the matching prefix before
    /// emitting native numbering, so the marker is not duplicated.
    pub marker: Option<String>,
}

/// Paragraph style.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParaStyle {
    /// Horizontal alignment.
    pub align: Align,
    /// Line spacing.
    pub line_spacing: LineSpacing,
    /// Space before the paragraph.
    pub space_before: Twips,
    /// Space after the paragraph.
    pub space_after: Twips,
    /// Space before in hundredths of a line (`w:beforeLines`). One line is the single line
    /// height of the paragraph's own font, which only the layout knows, so the value stays in
    /// line units until then and takes precedence over `space_before`.
    pub space_before_lines: Option<f64>,
    /// Space after in hundredths of a line (`w:afterLines`); takes precedence over `space_after`.
    pub space_after_lines: Option<f64>,
    /// First-line indent.
    pub first_line_indent: Twips,
    /// Left indent.
    pub left_indent: Twips,
    /// Right indent.
    pub right_indent: Twips,
    /// Keep with the next paragraph on the same page.
    pub keep_with_next: bool,
    /// Suppress the space between paragraphs that share this style
    /// (`w:contextualSpacing`).
    pub contextual_spacing: bool,
    /// Keep all lines of the paragraph on the same page.
    pub keep_lines_together: bool,
    /// Tab stops (relative to the left edge of the text area), used in ascending `position` order.
    pub tabs: Vec<TabStop>,
    /// Named style ID.
    pub style_id: Option<String>,
}

/// A tab stop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabStop {
    /// Position: relative to the left edge of the text area, in twips.
    pub position: Twips,
    /// Alignment.
    pub align: TabAlign,
    /// Leader.
    pub leader: TabLeader,
}

impl TabStop {
    /// Create a tab stop.
    pub fn new(position: Twips, align: TabAlign, leader: TabLeader) -> Self {
        Self {
            position,
            align,
            leader,
        }
    }
}

/// Tab stop alignment: determines how the text after the tab character is placed relative to the tab stop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TabAlign {
    /// Left-aligned: the text starts at the tab stop.
    #[default]
    Left,
    /// Centered: the text is centered on the tab stop.
    Center,
    /// Right-aligned: the text ends at the tab stop.
    Right,
    /// Decimal-aligned: the decimal point falls on the tab stop; without a decimal point, right-aligned.
    Decimal,
}

/// Tab stop leader: fills the blank space left by the tab character.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TabLeader {
    /// No fill.
    #[default]
    None,
    /// Dotted line (common in tables of contents).
    Dot,
    /// Dashed line.
    Dash,
    /// Solid line.
    Line,
}

/// Horizontal alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Align {
    /// Left-aligned.
    #[default]
    Left,
    /// Centered.
    Center,
    /// Right-aligned.
    Right,
    /// Justified.
    Justify,
}

/// Line spacing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum LineSpacing {
    /// Single spacing.
    #[default]
    Single,
    /// Multiple spacing.
    Multiple(f64),
    /// Spacing as a multiple of PowerPoint's single line, where single is the
    /// larger of the font's own line height and 1.2 times the font size.
    /// Like [`LineSpacing::Multiple`] the factor is applied after that base.
    MultipleEm(f64),
    /// Exact spacing.
    Exact(Twips),
    /// Minimum spacing.
    AtLeast(Twips),
}

/// Inline content.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Inline {
    /// Text.
    Text(TextRun),
    /// An inline image.
    Image(InlineImage),
    /// A mathematical formula.
    Math(MathRun),
    /// A field.
    Field(Field),
    /// A hyperlink.
    Link(Link),
    /// A footnote or endnote reference.
    Note(NoteRef),
    /// A running page-mark event; it contributes no visible content.
    Mark(PageMark),
}

/// A mathematical formula.
///
/// The source is a LaTeX math fragment without surrounding delimiters. The
/// layout stage parses and lays it out with the math backend; the source is
/// retained for semantic round-trips and diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub struct MathRun {
    /// LaTeX math source.
    pub source: String,
    /// Whether this is a display-style formula.
    pub display: bool,
    /// Character style used for sizing and colour.
    pub style: TextStyle,
}

impl MathRun {
    /// Create an inline math run.
    pub fn new(source: impl Into<String>, style: TextStyle) -> Self {
        Self {
            source: source.into(),
            display: false,
            style,
        }
    }

    /// Make this a display-style formula.
    pub fn display(mut self) -> Self {
        self.display = true;
        self
    }
}

/// A run of styled text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextRun {
    /// Text content.
    pub text: String,
    /// Text style.
    pub style: TextStyle,
    /// Named character style ID.
    pub style_id: Option<String>,
}

impl TextRun {
    /// Create a text run.
    pub fn new(text: impl Into<String>, style: TextStyle) -> Self {
        Self {
            text: text.into(),
            style,
            style_id: None,
        }
    }
}

/// An outline drawn around text glyphs.
#[derive(Clone, Debug, PartialEq)]
pub struct TextOutline {
    /// Line width, millimetres.
    pub width: f64,
    /// Line colour.
    pub color: Rgba,
}

/// Text style.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// Font stack.
    pub family: FontFamily,
    /// Font size.
    pub size: Twips,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Underline.
    pub underline: bool,
    /// Strikethrough.
    pub strike: bool,
    /// Text color.
    pub color: Rgba,
    /// Superscript.
    pub superscript: bool,
    /// Subscript.
    pub subscript: bool,
    /// Extra advance added after every character, in twips; negative values
    /// condense the text.
    pub letter_spacing: Twips,
    /// Outline drawn around the glyphs; `None` when the text has none.
    pub outline: Option<TextOutline>,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            family: FontFamily::default(),
            size: Twips::from_pt(12.0),
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            color: Rgba::BLACK,
            superscript: false,
            subscript: false,
            letter_spacing: Twips::ZERO,
            outline: None,
        }
    }
}

/// A font family and its fallback chain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontFamily {
    /// Preferred font family name.
    pub name: String,
    /// Font family names to fall back to, in order.
    pub fallback: Vec<String>,
}

impl FontFamily {
    /// Create a font family.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            fallback: Vec::new(),
        }
    }
}

/// A block-level image.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageBlock {
    /// Image resource ID.
    pub image: AssetId,
    /// Display size; `None` means use the intrinsic size.
    pub size: Option<(Twips, Twips)>,
    /// Horizontal alignment.
    pub align: Align,
    /// Alternative text.
    pub alt: Option<String>,
}

impl ImageBlock {
    /// Create a block-level image.
    pub fn new(image: AssetId) -> Self {
        Self {
            image,
            size: None,
            align: Align::Left,
            alt: None,
        }
    }
}

/// An inline image.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineImage {
    /// Image resource ID.
    pub image: AssetId,
    /// Display size; `None` means use the intrinsic size.
    pub size: Option<(Twips, Twips)>,
    /// Alternative text.
    pub alt: Option<String>,
}

impl InlineImage {
    /// Create an inline image.
    pub fn new(image: AssetId) -> Self {
        Self {
            image,
            size: None,
            alt: None,
        }
    }
}

/// A resolvable field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// Field kind.
    pub kind: FieldKind,
    /// Cached result from the source file.
    pub cached_text: Option<String>,
}

impl Field {
    /// Create a field.
    pub fn new(kind: FieldKind) -> Self {
        Self {
            kind,
            cached_text: None,
        }
    }
}

/// A running page mark from `\markboth`, `\markleft` or `\markright`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageMark {
    /// Left component, usually set by `\markboth` or `\markleft`.
    pub left: Option<String>,
    /// Right component, usually set by `\markboth` or `\markright`.
    pub right: Option<String>,
}

/// Field kind.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldKind {
    /// Current page number.
    PageNumber,
    /// Total page count.
    TotalPages,
    /// Current date.
    Date,
    /// Reference to a bookmark.
    Ref(crate::asset::AnchorId),
    /// Left component of the last page mark on the page.
    LeftMark,
    /// Right component of the first page mark on the page.
    RightMark,
}

/// Note kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoteKind {
    /// Footnote: placed at the bottom of the page containing the reference.
    Footnote,
    /// Endnote: placed at the end of the document.
    Endnote,
}

/// A note reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoteRef {
    /// Note kind.
    pub kind: NoteKind,
    /// Note ID unique within the document.
    pub id: u32,
}

impl NoteRef {
    /// Create a reference.
    pub fn new(kind: NoteKind, id: u32) -> Self {
        Self { kind, id }
    }
}

/// The content of a note.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// Note ID, corresponding to [NoteRef::id].
    pub id: u32,
    /// Note kind.
    pub kind: NoteKind,
    /// Note body.
    pub blocks: Vec<Block>,
}

impl Note {
    /// Create a note.
    pub fn new(kind: NoteKind, id: u32, blocks: Vec<Block>) -> Self {
        Self { id, kind, blocks }
    }
}

/// A hyperlink.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// Link target.
    pub target: LinkTarget,
    /// Link text or other inline content.
    pub runs: Vec<Inline>,
}

impl Link {
    /// Create a hyperlink.
    pub fn new(target: LinkTarget, runs: Vec<Inline>) -> Self {
        Self { target, runs }
    }
}

/// A link target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LinkTarget {
    /// An external URI.
    Uri(String),
    /// An anchor within the document.
    Anchor(crate::asset::AnchorId),
    /// A page within the document.
    Page(usize),
}

/// An automatic table-of-contents block.
#[derive(Clone, Debug, PartialEq)]
pub struct TocBlock {
    /// Maximum heading level to collect.
    pub max_level: u8,
    /// Table-of-contents title; `None` means do not display a title.
    pub title: Option<String>,
    /// Table-of-contents style.
    pub style: TocStyle,
}

impl Default for TocBlock {
    fn default() -> Self {
        Self {
            max_level: 3,
            title: None,
            style: TocStyle::default(),
        }
    }
}

/// Table-of-contents style.
#[derive(Clone, Debug, PartialEq)]
pub struct TocStyle {
    /// Table-of-contents title style.
    pub title_style: TextStyle,
    /// Entry text style.
    pub entry_style: TextStyle,
    /// Page number style.
    pub page_number_style: TextStyle,
    /// Whether to use a dotted leader.
    pub dot_leader: bool,
    /// Indent per level.
    pub indent_per_level: Twips,
}

impl Default for TocStyle {
    fn default() -> Self {
        Self {
            title_style: TextStyle::default(),
            entry_style: TextStyle::default(),
            page_number_style: TextStyle::default(),
            dot_leader: true,
            indent_per_level: Twips::from_pt(12.0),
        }
    }
}

/// Declared table width.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum TableWidth {
    /// Width is determined by the columns (the default).
    #[default]
    Auto,
    /// Fixed width.
    Twips(Twips),
    /// Percentage of the text block width (0–100).
    Percent(f64),
}

/// A table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    /// Column definitions.
    pub columns: Vec<Column>,
    /// Rows.
    pub rows: Vec<Row>,
    /// How many leading rows are headers repeated across pages.
    pub header_rows: u32,
    /// Table borders.
    pub borders: TableBorders,
    /// Cell padding.
    pub cell_padding: Margins,
    /// Horizontal alignment within the text block.
    pub alignment: Align,
    /// Left indent from the text block edge (millimeters).
    pub indent: Twips,
    /// Declared table width.
    pub width: TableWidth,
    /// Whether column widths should be derived from cell content.
    pub autofit: bool,
    /// Table look flags.
    pub look: TableLook,
    /// Optional Word table style ID (`w:tblStyle`).
    pub style_id: Option<String>,
}

impl Table {
    /// Create an empty table.
    pub fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            header_rows: 0,
            borders: TableBorders::default(),
            cell_padding: Margins::default(),
            alignment: Align::Left,
            indent: Twips::default(),
            width: TableWidth::Auto,
            autofit: false,
            look: TableLook::default(),
            style_id: None,
        }
    }
}

/// A column width definition.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum ColumnWidth {
    /// A fixed width.
    Twips(Twips),
    /// A weight for distributing the remaining width.
    Weight(u16),
}

/// A table column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    /// Column width.
    pub width: ColumnWidth,
}

/// How a table row's declared height is interpreted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RowHeightRule {
    /// Height is determined by the content; the declared value is ignored.
    Auto,
    /// The row is at least the declared height.
    #[default]
    AtLeast,
    /// The row is exactly the declared height (content may overflow).
    Exact,
}

/// A table row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// Cells.
    pub cells: Vec<Cell>,
    /// Optional fixed row height.
    pub height: Option<Twips>,
    /// How `height` is interpreted.
    pub height_rule: RowHeightRule,
    /// Whether the row may be split across pages.
    pub cant_split: bool,
    /// Whether this is a header row.
    pub is_header: bool,
}

impl Row {
    /// Create a row.
    pub fn new(cells: Vec<Cell>) -> Self {
        Self {
            cells,
            height: None,
            height_rule: RowHeightRule::AtLeast,
            cant_split: false,
            is_header: false,
        }
    }
}

/// Vertical alignment of content inside a table cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VerticalAlign {
    /// Align to the top edge.
    #[default]
    Top,
    /// Center vertically.
    Center,
    /// Align to the bottom edge.
    Bottom,
}

/// Per-cell border overrides; `None` falls back to the table border.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellBorders {
    /// Top border.
    pub top: Option<Border>,
    /// Right border.
    pub right: Option<Border>,
    /// Bottom border.
    pub bottom: Option<Border>,
    /// Left border.
    pub left: Option<Border>,
}

/// A table cell.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    /// Cell content.
    pub blocks: Vec<Block>,
    /// Number of columns spanned horizontally (gridSpan), at least 1.
    pub span: u32,
    /// Vertical merge state (`vMerge`).
    pub v_merge: VMerge,
    /// Optional per-cell margins; `None` uses the table's cell padding.
    pub padding: Option<Margins>,
    /// Per-cell border overrides.
    pub borders: CellBorders,
    /// Vertical alignment of the cell content.
    pub vertical_align: VerticalAlign,
    /// Optional cell background color.
    pub shading: Option<Rgba>,
}

impl Cell {
    /// Create a normal cell.
    pub fn new(blocks: Vec<Block>) -> Self {
        Self {
            blocks,
            span: 1,
            v_merge: VMerge::None,
            padding: None,
            borders: CellBorders::default(),
            vertical_align: VerticalAlign::Top,
            shading: None,
        }
    }

    /// Set the number of horizontally spanned columns.
    pub fn with_span(mut self, span: u32) -> Self {
        self.span = span.max(1);
        self
    }

    /// Set the vertical merge state.
    pub fn with_v_merge(mut self, v_merge: VMerge) -> Self {
        self.v_merge = v_merge;
        self
    }
}

/// The vertical merge state of a cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VMerge {
    /// Not part of a vertical merge.
    #[default]
    None,
    /// The starting cell of a merge group (`vMerge restart`); the content is written here.
    Restart,
    /// A continuation cell of a merge group (`vMerge continue`); its content is empty and is covered by the cell above.
    Continue,
}

/// Border line style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BorderStyle {
    /// Solid line.
    #[default]
    Solid,
    /// Dashed line.
    Dashed,
    /// Dotted line.
    Dotted,
    /// Double line.
    Double,
}

/// A single border.
#[derive(Clone, Debug, PartialEq)]
pub struct Border {
    /// Line width.
    pub width: Twips,
    /// Color.
    pub color: Rgba,
    /// Line style.
    pub style: BorderStyle,
}

impl Default for Border {
    fn default() -> Self {
        Self {
            width: Twips::from_pt(0.5),
            color: Rgba::BLACK,
            style: BorderStyle::Solid,
        }
    }
}

/// A set of table borders.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableBorders {
    /// Outer border.
    pub outer: Option<Border>,
    /// Horizontal inner borders.
    pub horizontal: Option<Border>,
    /// Vertical inner borders.
    pub vertical: Option<Border>,
}

/// A named style sheet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleSheet {
    /// Default paragraph style.
    pub default_paragraph: ParaStyle,
    /// Default character style.
    pub default_character: TextStyle,
    /// ID of the paragraph style marked as default (`w:default="1"`), if any.
    pub default_paragraph_style: Option<String>,
    /// ID of the character style marked as default, if any.
    pub default_character_style: Option<String>,
    /// Named paragraph styles.
    pub paragraph: Vec<NamedStyle<ParagraphStyle>>,
    /// Named character styles.
    pub character: Vec<NamedStyle<TextStyle>>,
    /// Named table styles.
    pub table: Vec<NamedStyle<TableStyle>>,
    /// Native list numbering definitions.
    pub numbering: Vec<NumberingDefinition>,
}

/// Properties of a named paragraph style.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParagraphStyle {
    /// Paragraph properties.
    pub para: ParaStyle,
    /// Character properties that paragraphs using this style inherit.
    pub run: TextStyle,
}

/// Conditional formatting region of a table style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableStyleRegion {
    /// The whole table.
    #[default]
    WholeTable,
    /// Header row.
    FirstRow,
    /// Last row.
    LastRow,
    /// First column.
    FirstColumn,
    /// Last column.
    LastColumn,
    /// Odd horizontal band.
    Band1Horizontal,
    /// Even horizontal band.
    Band2Horizontal,
    /// Odd vertical band.
    Band1Vertical,
    /// Even vertical band.
    Band2Vertical,
    /// North-east corner cell.
    NorthEastCell,
    /// North-west corner cell.
    NorthWestCell,
    /// South-east corner cell.
    SouthEastCell,
    /// South-west corner cell.
    SouthWestCell,
}

/// Conditional table-style formatting for one region.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableStyleConditional {
    /// Region the formatting applies to.
    pub region: TableStyleRegion,
    /// Cell shading fill.
    pub fill: Option<Rgba>,
    /// Paragraph properties for cell paragraphs.
    pub paragraph: Option<ParaStyle>,
}

/// Table-style look flags (`w:tblLook`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableLook {
    /// First-row conditional formatting is enabled.
    pub first_row: Option<bool>,
    /// Last-row conditional formatting is enabled.
    pub last_row: Option<bool>,
    /// First-column conditional formatting is enabled.
    pub first_column: Option<bool>,
    /// Last-column conditional formatting is enabled.
    pub last_column: Option<bool>,
    /// Odd/even horizontal banding is enabled.
    pub band_rows: Option<bool>,
    /// Odd/even vertical banding is enabled.
    pub band_columns: Option<bool>,
}

/// Properties of a named table style.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableStyle {
    /// Table borders.
    pub borders: TableBorders,
    /// Cell padding.
    pub cell_padding: Margins,
    /// Horizontal alignment within the text block.
    pub alignment: Align,
    /// Left indent from the text block edge.
    pub indent: Twips,
    /// Declared table width.
    pub width: TableWidth,
    /// Whether column widths are content-driven.
    pub autofit: bool,
    /// Table look flags.
    pub look: TableLook,
    /// Paragraph properties for cell paragraphs.
    pub paragraph: ParaStyle,
    /// Conditional formats in declaration order.
    pub conditional: Vec<TableStyleConditional>,
}

/// A named style.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedStyle<T> {
    /// Style ID.
    pub id: String,
    /// Display name.
    pub name: String,
    /// ID of the parent style this is based on.
    pub based_on: Option<String>,
    /// Style properties.
    pub props: T,
}

/// An attachment.
#[derive(Clone, Debug, PartialEq)]
pub struct Attachment {
    /// Attachment metadata.
    pub info: AttachmentInfo,
    /// Attachment bytes.
    pub bytes: Arc<[u8]>,
}

#[cfg(test)]
mod tests {
    use super::{Block, FlowDocument, Margins, PageSetup, Paragraph, TextStyle, Twips};
    use crate::meta::Metadata;

    #[test]
    fn new_document_has_a4_section() {
        let document = FlowDocument::new(Metadata::default());
        assert_eq!(document.sections.len(), 1);
        assert_eq!(document.sections[0].setup.width, PageSetup::a4().width);
    }

    #[test]
    fn push_creates_default_section_when_missing() {
        let mut document = FlowDocument::new(Metadata::default());
        document.sections.clear();
        document.push(Block::Paragraph(Paragraph::plain(
            "hello",
            TextStyle::default(),
        )));
        assert_eq!(document.sections.len(), 1);
        assert_eq!(document.sections[0].blocks.len(), 1);
    }

    #[test]
    fn uniform_margins_apply_to_all_sides() {
        let margins = Margins::uniform(Twips(720));
        assert_eq!(margins.top, margins.bottom);
        assert_eq!(margins.left, margins.right);
    }
}
