//! Text body parsing: `p:txBody` into the blocks of a flow box.
//!
//! PresentationML text is DrawingML (§21.1): a body with insets, anchoring,
//! wrapping and an autofit mode, holding paragraphs of runs. This module maps it
//! onto a [`ofdbox_folio_ir::FlowBox`] of ordinary Flow IR blocks, so the page
//! engine typesets it: paragraph indents and spacing, line spacing, alignment,
//! tab stops, bullets as marker runs, and run styles.
//!
//! Approximations, all reported:
//!
//! - a theme font reference (`+mn-lt`, `+mj-ea`) that the theme cannot resolve
//!   is counted and the default face is used;
//! - `just`/`dist` anchoring is drawn as top anchoring and `dist` alignment as
//!   justified;
//! - a baseline shift is reduced to superscript/subscript, and small caps and
//!   highlight are not drawn; a text outline that is not a solid colour is
//!   skipped, a glow is approximated by a zero-offset shadow, a reflection is
//!   approximated by four mirrored fade bands, and text inner shadows/soft edges
//!   are not drawn;
//! - fields use their cached `a:t` text, and bullet pictures are skipped.

use ofdbox_folio_ir::{
    Align, Autofit, Block, BoxWrap, DiagnosticCode, FontFamily, Inline, Insets, LineSpacing,
    ParaStyle, Paragraph, Rgba, Shadow, TabAlign, TabLeader, TabStop, TextOutline, TextRun,
    TextStyle, Twips, VerticalAlign, WordArt, WritingMode,
};

use crate::PptxError;
use crate::presentation::emu_to_mm;
use crate::shape::{ParseCtx, Reflection};
use crate::xml::{XmlReader, attr, attr_f64, attr_u64, skip_element, xml_error};

/// Levels a paragraph can nest to (`a:pPr@lvl` is 0..=8).
const MAX_LEVEL: usize = 9;

/// PowerPoint's default text style for a text box: 18 pt in the theme's minor
/// Latin face, used until `defaultTextStyle` and the master cascade are read.
fn default_text_style(ctx: &ParseCtx) -> TextStyle {
    let mut style = TextStyle {
        size: Twips::from_pt(18.0),
        ..TextStyle::default()
    };
    let Some(theme) = ctx.theme.as_ref() else {
        return style;
    };
    if let Some(latin) = theme.font("+mn-lt") {
        style.family = FontFamily::new(latin);
    }
    // Text that names no face of its own is set in the theme's minor Latin face,
    // with the minor East Asian face for the characters it lacks.
    if let Some(east_asian) = theme.font("+mn-ea")
        && !style.family.fallback.contains(&east_asian)
    {
        style.family.fallback.push(east_asian);
    }
    style
}

/// The paragraph properties a level or a paragraph declares.
///
/// Levels cascade: a shape's `a:lstStyle` sits over its layout placeholder's,
/// which sits over the master placeholder's, which sits over the master's
/// `p:txStyles`. A field nobody declares keeps the default, so every field is
/// optional.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParaOverlay {
    /// Horizontal alignment.
    pub align: Option<Align>,
    /// Line spacing.
    pub line_spacing: Option<LineSpacing>,
    /// Space before the paragraph.
    pub space_before: Option<Twips>,
    /// Space after the paragraph.
    pub space_after: Option<Twips>,
    /// Space before in hundredths of a line (`a:spcPct`).
    pub space_before_lines: Option<f64>,
    /// Space after in hundredths of a line (`a:spcPct`).
    pub space_after_lines: Option<f64>,
    /// First-line indent.
    pub first_line_indent: Option<Twips>,
    /// Left indent.
    pub left_indent: Option<Twips>,
    /// Tab stops.
    pub tabs: Option<Vec<TabStop>>,
}

impl ParaOverlay {
    /// Write the declared fields into `style`.
    pub fn apply(&self, style: &mut ParaStyle) {
        if let Some(align) = self.align {
            style.align = align;
        }
        if let Some(spacing) = self.line_spacing {
            style.line_spacing = spacing;
        }
        if let Some(value) = self.space_before {
            style.space_before = value;
            style.space_before_lines = None;
        }
        if let Some(value) = self.space_after {
            style.space_after = value;
            style.space_after_lines = None;
        }
        if let Some(value) = self.space_before_lines {
            style.space_before_lines = Some(value);
        }
        if let Some(value) = self.space_after_lines {
            style.space_after_lines = Some(value);
        }
        if let Some(value) = self.first_line_indent {
            style.first_line_indent = value;
        }
        if let Some(value) = self.left_indent {
            style.left_indent = value;
        }
        if let Some(tabs) = &self.tabs {
            style.tabs = tabs.clone();
        }
    }

    /// Take every field `other` declares.
    fn overlay_from(&mut self, other: &ParaOverlay) {
        if other.align.is_some() {
            self.align = other.align;
        }
        if other.line_spacing.is_some() {
            self.line_spacing = other.line_spacing;
        }
        if other.space_before.is_some() {
            self.space_before = other.space_before;
            self.space_before_lines = None;
        }
        if other.space_after.is_some() {
            self.space_after = other.space_after;
            self.space_after_lines = None;
        }
        if other.space_before_lines.is_some() {
            self.space_before_lines = other.space_before_lines;
            self.space_before = None;
        }
        if other.space_after_lines.is_some() {
            self.space_after_lines = other.space_after_lines;
            self.space_after = None;
        }
        if other.first_line_indent.is_some() {
            self.first_line_indent = other.first_line_indent;
        }
        if other.left_indent.is_some() {
            self.left_indent = other.left_indent;
        }
        if other.tabs.is_some() {
            self.tabs = other.tabs.clone();
        }
    }
}

/// The run properties a level or a run declares.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunOverlay {
    /// Latin face name.
    pub family: Option<String>,
    /// East Asian and complex-script faces, in declared order.
    pub fallbacks: Vec<String>,
    /// Font size.
    pub size: Option<Twips>,
    /// Bold.
    pub bold: Option<bool>,
    /// Italic.
    pub italic: Option<bool>,
    /// Underline.
    pub underline: Option<bool>,
    /// Strikethrough.
    pub strike: Option<bool>,
    /// Text colour.
    pub color: Option<Rgba>,
    /// Superscript.
    pub superscript: Option<bool>,
    /// Subscript.
    pub subscript: Option<bool>,
    /// Letter spacing added after every character.
    pub letter_spacing: Option<Twips>,
    /// Outline drawn around the glyphs.
    pub outline: Option<TextOutline>,
}

impl RunOverlay {
    /// Write the declared fields into `style`.
    pub fn apply(&self, style: &mut TextStyle) {
        if let Some(family) = &self.family {
            style.family.name = family.clone();
        } else if style.family.name.is_empty()
            && let Some(first) = self.fallbacks.first()
        {
            // A face declared only for East Asian or complex text becomes the
            // primary face of a style that has none.
            style.family.name = first.clone();
        }
        for fallback in &self.fallbacks {
            if !style.family.fallback.contains(fallback) {
                style.family.fallback.push(fallback.clone());
            }
        }
        if let Some(size) = self.size {
            style.size = size;
        }
        if let Some(value) = self.bold {
            style.bold = value;
        }
        if let Some(value) = self.italic {
            style.italic = value;
        }
        if let Some(value) = self.underline {
            style.underline = value;
        }
        if let Some(value) = self.strike {
            style.strike = value;
        }
        if let Some(ref color) = self.color {
            style.color = color.clone();
        }
        if let Some(value) = self.superscript {
            style.superscript = value;
        }
        if let Some(value) = self.subscript {
            style.subscript = value;
        }
        if let Some(spacing) = self.letter_spacing {
            style.letter_spacing = spacing;
        }
        if let Some(ref outline) = self.outline {
            style.outline = Some(outline.clone());
        }
    }

    /// Take every field `other` declares.
    fn overlay_from(&mut self, other: &RunOverlay) {
        if other.family.is_some() {
            self.family = other.family.clone();
        }
        for fallback in &other.fallbacks {
            if !self.fallbacks.contains(fallback) {
                self.fallbacks.push(fallback.clone());
            }
        }
        if other.size.is_some() {
            self.size = other.size;
        }
        if other.bold.is_some() {
            self.bold = other.bold;
        }
        if other.italic.is_some() {
            self.italic = other.italic;
        }
        if other.underline.is_some() {
            self.underline = other.underline;
        }
        if other.strike.is_some() {
            self.strike = other.strike;
        }
        if other.color.is_some() {
            self.color = other.color.clone();
        }
        if other.superscript.is_some() {
            self.superscript = other.superscript;
        }
        if other.subscript.is_some() {
            self.subscript = other.subscript;
        }
        if other.letter_spacing.is_some() {
            self.letter_spacing = other.letter_spacing;
        }
        if other.outline.is_some() {
            self.outline = other.outline.clone();
        }
    }
}

/// One level of a template's text properties.
#[derive(Clone, Debug, Default)]
pub(crate) struct LevelStyle {
    /// Paragraph properties the level declares.
    pub paragraph: ParaOverlay,
    /// Run properties the level declares.
    pub run: RunOverlay,
    /// Bullet of that level; `None` when the level declares none.
    pub bullet: Option<Bullet>,
    /// How the bullet marker is drawn (font, colour, size).
    pub bullet_style: BulletStyle,
    /// Outer shadow of the level's text; `None` when the level declares none.
    pub shadow: Option<Shadow>,
    /// Reflection of the level's text; `None` when the level declares none.
    pub reflection: Option<Reflection>,
}

impl LevelStyle {
    /// This level with `over` laid on top: a closer level wins field by field.
    fn merged_with(&self, over: &LevelStyle) -> LevelStyle {
        let mut merged = self.clone();
        merged.paragraph.overlay_from(&over.paragraph);
        merged.run.overlay_from(&over.run);
        merged.bullet_style.overlay_from(&over.bullet_style);
        if over.bullet.is_some() {
            merged.bullet = over.bullet.clone();
        }
        if over.shadow.is_some() {
            merged.shadow = over.shadow.clone();
        }
        if over.reflection.is_some() {
            merged.reflection = over.reflection.clone();
        }
        merged
    }
}

/// Text properties per outline level, from `p:txStyles` or an `a:lstStyle`.
#[derive(Clone, Debug, Default)]
pub(crate) struct TemplateText {
    /// Level per outline depth, 0-based; a missing level falls back to the
    /// nearest shallower one.
    pub levels: Vec<Option<LevelStyle>>,
}

impl TemplateText {
    /// The style of a level, falling back to the nearest shallower defined level.
    pub fn level(&self, level: u8) -> Option<&LevelStyle> {
        let index = usize::from(level);
        self.levels
            .get(index)
            .and_then(|entry| entry.as_ref())
            .or_else(|| {
                self.levels
                    .iter()
                    .take(index)
                    .rev()
                    .find_map(|entry| entry.as_ref())
            })
    }

    /// Whether no level is defined.
    pub fn is_empty(&self) -> bool {
        self.levels.iter().all(Option::is_none)
    }

    /// This list with `over` laid on top: the levels of `over` replace or refine
    /// the levels of `self`, the way a shape's `a:lstStyle` sits over the
    /// placeholder and master styles it inherits.
    pub fn merged_with(&self, over: &TemplateText) -> TemplateText {
        let mut levels: Vec<Option<LevelStyle>> = vec![None; MAX_LEVEL];
        for (index, slot) in levels.iter_mut().enumerate() {
            let base = self.levels.get(index).and_then(Option::as_ref);
            let top = over.levels.get(index).and_then(Option::as_ref);
            *slot = match (base, top) {
                (Some(base), Some(top)) => Some(base.merged_with(top)),
                (Some(base), None) => Some(base.clone()),
                (None, Some(top)) => Some(top.clone()),
                (None, None) => None,
            };
        }
        TemplateText { levels }
    }
}

/// Text defaults from a shape's `a:fontRef`: the face and colour apply to
/// every outline level as the base its own `a:lstStyle` refines.
pub(crate) fn font_reference_style(family: Option<String>, color: Option<Rgba>) -> TemplateText {
    if family.is_none() && color.is_none() {
        return TemplateText::default();
    }
    let run = RunOverlay {
        family,
        color,
        ..RunOverlay::default()
    };
    let level = LevelStyle {
        run,
        ..LevelStyle::default()
    };
    TemplateText {
        levels: (0..MAX_LEVEL).map(|_| Some(level.clone())).collect(),
    }
}

/// The master's three text-style roles.
#[derive(Clone, Debug, Default)]
pub(crate) struct TxTemplates {
    /// Title and centre-title placeholders.
    pub title: TemplateText,
    /// Body, object and other content placeholders.
    pub body: TemplateText,
    /// Date, footer and slide-number placeholders.
    pub other: TemplateText,
}

/// Parse a `p:txStyles` subtree; the caller has consumed its start tag.
pub(crate) fn parse_tx_styles(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<TxTemplates, PptxError> {
    let mut templates = TxTemplates::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "titleStyle" => templates.title = parse_level_styles(reader, ctx)?,
                "bodyStyle" => templates.body = parse_level_styles(reader, ctx)?,
                "otherStyle" => templates.other = parse_level_styles(reader, ctx)?,
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => return Ok(templates),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:txStyles has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_level_styles(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<TemplateText, PptxError> {
    let mut levels: Vec<Option<LevelStyle>> = vec![None; MAX_LEVEL];
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                let name = element.local_name().as_ref().to_owned();
                if let Some(index) = level_index(&name) {
                    let mut draft = ParaDraft::default();
                    parse_para_props(reader, ctx, &element, true, &mut draft)?;
                    levels[index] = Some(LevelStyle {
                        paragraph: draft.paragraph,
                        run: draft.run,
                        bullet: draft.own_bullet,
                        bullet_style: draft.own_bullet_style,
                        shadow: draft.own_shadow,
                        reflection: draft.own_reflection,
                    });
                } else {
                    skip_element(reader, &element)?;
                }
            }
            quick_xml::events::Event::Empty(element) => {
                if let Some(index) = level_index(element.local_name().as_ref()) {
                    levels[index] = Some(LevelStyle::default());
                }
            }
            quick_xml::events::Event::End(_) => return Ok(TemplateText { levels }),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:titleStyle has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// Read the presentation part's `p:defaultTextStyle`.
///
/// The presentation root is descended; its other children are skipped. Returns
/// `None` when the part declares no default text style or it cannot be parsed.
pub(crate) fn parse_default_text_style(text: &str, ctx: &mut ParseCtx) -> Option<TemplateText> {
    let mut reader = XmlReader::from_str(text);
    loop {
        match reader.read_event().ok()? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "defaultTextStyle" => return parse_level_styles(&mut reader, ctx).ok(),
                "presentation" => {}
                _ => skip_element(&mut reader, &element).ok()?,
            },
            quick_xml::events::Event::Eof => return None,
            _ => {}
        }
    }
}

/// Index of `lvl1pPr` … `lvl9pPr`, zero-based.
fn level_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("lvl")?.strip_suffix("pPr")?;
    let level: usize = digits.parse().ok()?;
    (1..=MAX_LEVEL).contains(&level).then_some(level - 1)
}

/// A parsed text body, before it becomes a [`ofdbox_folio_ir::FlowBox`].
#[derive(Clone, Debug)]
pub(crate) struct TextBody {
    /// Distance the text keeps from the box edges.
    pub insets: Insets,
    /// Vertical placement of the text block.
    pub anchor: VerticalAlign,
    /// Line wrapping.
    pub wrap: BoxWrap,
    /// What to do when the text does not fit.
    pub autofit: Autofit,
    /// Font scale a `a:normAutofit` saved (1.0 when absent).
    pub font_scale: f64,
    /// Line-spacing reduction a `a:normAutofit` saved (0.0 when absent).
    pub spacing_reduction: f64,
    /// Writing direction.
    pub writing_mode: WritingMode,
    /// Number of text columns.
    pub columns: u16,
    /// WordArt fitting and warp; `None` for an ordinary text box.
    pub wordart: Option<WordArt>,
    /// Paragraphs.
    pub blocks: Vec<Block>,
    /// Outer shadow of the body's runs, if any.
    ///
    /// A flow box has no per-run effect slot, so the body keeps the first shadow
    /// its runs declare and counts the runs that disagree.
    pub text_shadow: Option<Shadow>,
    /// Reflection of the body's runs, if any.
    pub text_reflection: Option<Reflection>,
    /// The body's own `a:lstStyle` levels.
    ///
    /// A slide's placeholder carries the overrides PowerPoint applies on top of
    /// the layout's, so the template reader keeps them.
    pub list_style: TemplateText,
}

impl Default for TextBody {
    fn default() -> Self {
        Self {
            // DrawingML defaults: 2.54 mm left/right, 1.27 mm top/bottom.
            insets: Insets {
                left: 2.54,
                top: 1.27,
                right: 2.54,
                bottom: 1.27,
            },
            anchor: VerticalAlign::Top,
            wrap: BoxWrap::Wrap,
            autofit: Autofit::None,
            font_scale: 1.0,
            spacing_reduction: 0.0,
            writing_mode: WritingMode::Horizontal,
            columns: 1,
            wordart: None,
            blocks: Vec::new(),
            text_shadow: None,
            text_reflection: None,
            list_style: TemplateText::default(),
        }
    }
}

impl TextBody {
    /// Turn the body into a flow box of the shape's extent.
    /// The box's local space is the shape's local space, so the box transform
    /// stays the identity and the shape's own transform carries placement and
    /// rotation for both.
    pub fn into_flow_box(self, extent: ofdbox_folio_ir::Size) -> ofdbox_folio_ir::FlowBox {
        let mut flow = ofdbox_folio_ir::FlowBox::new(extent, self.blocks);
        // A tiny shape can be smaller than its own insets; keep a quarter of the
        // box free on each side rather than producing a box with no text area.
        let mut insets = self.insets;
        if insets.left + insets.right >= extent.width {
            insets.left = extent.width / 4.0;
            insets.right = extent.width / 4.0;
        }
        if insets.top + insets.bottom >= extent.height {
            insets.top = extent.height / 4.0;
            insets.bottom = extent.height / 4.0;
        }
        flow.insets = insets;
        flow.anchor = self.anchor;
        flow.wrap = self.wrap;
        flow.autofit = self.autofit;
        flow.writing_mode = self.writing_mode;
        flow.columns = self.columns;
        flow.wordart = self.wordart;
        flow
    }
}

/// `a:bodyPr` properties a part declares; `None` fields are not declared here.
///
/// A layout placeholder overlays the master placeholder's declarations and a
/// slide overlays its layout's, so unspecified attributes (anchor, insets,
/// autofit) keep inheriting.
#[derive(Clone, Debug, Default)]
pub(crate) struct BodyOverlay {
    /// Left inset, millimetres.
    pub left: Option<f64>,
    /// Top inset, millimetres.
    pub top: Option<f64>,
    /// Right inset, millimetres.
    pub right: Option<f64>,
    /// Bottom inset, millimetres.
    pub bottom: Option<f64>,
    /// Vertical anchor.
    pub anchor: Option<VerticalAlign>,
    /// Line wrapping.
    pub wrap: Option<BoxWrap>,
    /// Autofit mode.
    pub autofit: Option<Autofit>,
    /// Saved font scale of an `a:normAutofit`.
    pub font_scale: Option<f64>,
    /// Saved line-spacing reduction of an `a:normAutofit`.
    pub spacing_reduction: Option<f64>,
    /// Writing direction.
    pub writing_mode: Option<WritingMode>,
    /// Number of text columns.
    pub columns: Option<u16>,
    /// WordArt fit/warp.
    pub wordart: Option<WordArt>,
}

impl BodyOverlay {
    /// Lay `over` (a closer part's declarations) over this overlay.
    pub fn merged_with(&self, over: &BodyOverlay) -> BodyOverlay {
        BodyOverlay {
            left: over.left.or(self.left),
            top: over.top.or(self.top),
            right: over.right.or(self.right),
            bottom: over.bottom.or(self.bottom),
            anchor: over.anchor.or(self.anchor),
            wrap: over.wrap.or(self.wrap),
            autofit: over.autofit.or(self.autofit),
            font_scale: over.font_scale.or(self.font_scale),
            spacing_reduction: over.spacing_reduction.or(self.spacing_reduction),
            writing_mode: over.writing_mode.or(self.writing_mode),
            columns: over.columns.or(self.columns),
            wordart: over.wordart.or(self.wordart),
        }
    }

    /// Apply these declarations onto a body; undeclared fields stay as they are.
    pub fn apply(&self, body: &mut TextBody) {
        if let Some(value) = self.left {
            body.insets.left = value;
        }
        if let Some(value) = self.top {
            body.insets.top = value;
        }
        if let Some(value) = self.right {
            body.insets.right = value;
        }
        if let Some(value) = self.bottom {
            body.insets.bottom = value;
        }
        if let Some(value) = self.anchor {
            body.anchor = value;
        }
        if let Some(value) = self.wrap {
            body.wrap = value;
        }
        if let Some(value) = self.autofit {
            body.autofit = value;
        }
        if let Some(value) = self.font_scale {
            body.font_scale = value;
        }
        if let Some(value) = self.spacing_reduction {
            body.spacing_reduction = value;
        }
        if let Some(value) = self.writing_mode {
            body.writing_mode = value;
        }
        if let Some(value) = self.columns {
            body.columns = value;
        }
        if let Some(value) = self.wordart {
            body.wordart = Some(value);
        }
    }
}

/// A bullet as written by the author, before it becomes marker text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Bullet {
    /// No bullet at all.
    None,
    /// A literal bullet character.
    Char(String),
    /// An automatic number of the given scheme.
    AutoNum {
        /// DrawingML scheme name, such as `arabicPeriod`.
        scheme: String,
        /// First number of the sequence.
        start: usize,
    },
}

/// Per-body counters for automatic numbering.
#[derive(Default)]
struct BulletCounters {
    levels: [usize; MAX_LEVEL],
}

impl BulletCounters {
    /// The next number at `level`; deeper levels restart.
    fn next(&mut self, level: u8) -> usize {
        let index = usize::from(level).min(MAX_LEVEL - 1);
        self.levels[index] += 1;
        for deeper in &mut self.levels[index + 1..] {
            *deeper = 0;
        }
        self.levels[index]
    }
}

/// How a bullet's marker is drawn, from `a:buFont`, `a:buClr` and
/// `a:buSzPct`/`a:buSzPts`. Each `None` keeps the text run's own value.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BulletStyle {
    /// Typeface for the marker character.
    pub typeface: Option<String>,
    /// Marker colour.
    pub color: Option<Rgba>,
    /// Marker size as a share of the run's size.
    pub size_percent: Option<f64>,
    /// Marker size in points; wins over the percentage.
    pub size_points: Option<f64>,
}

impl BulletStyle {
    /// Take every field `other` declares.
    fn overlay_from(&mut self, other: &BulletStyle) {
        if other.typeface.is_some() {
            self.typeface = other.typeface.clone();
        }
        if other.color.is_some() {
            self.color = other.color.clone();
        }
        if other.size_percent.is_some() {
            self.size_percent = other.size_percent;
            self.size_points = None;
        } else if other.size_points.is_some() {
            self.size_points = other.size_points;
            self.size_percent = None;
        }
    }
}

/// The state of one paragraph while it is parsed.
#[derive(Default)]
struct ParaDraft {
    /// Paragraph properties the paragraph declares itself.
    paragraph: ParaOverlay,
    /// Run properties its `defRPr` declares.
    run: RunOverlay,
    /// Bullet the paragraph declares itself.
    own_bullet: Option<Bullet>,
    /// Bullet decoration the paragraph declares itself.
    own_bullet_style: BulletStyle,
    /// Outer shadow its `defRPr` declares.
    own_shadow: Option<Shadow>,
    /// Reflection its `defRPr` declares.
    own_reflection: Option<Reflection>,
    /// Outline level, zero-based.
    level: u8,
    /// Resolved paragraph style: its level's with its own on top.
    style: ParaStyle,
    /// Resolved run style, the base of the paragraph's runs.
    default_run: Option<TextStyle>,
    /// Whether the resolved run style declares a size of its own.
    size_declared: bool,
    /// Resolved bullet: its level's unless the paragraph declares one.
    bullet: Option<Bullet>,
    /// Resolved bullet decoration.
    bullet_style: BulletStyle,
    /// Resolved outer shadow.
    shadow: Option<Shadow>,
    /// Resolved reflection.
    reflection: Option<Reflection>,
}

/// Parse a `p:txBody` subtree; the caller has consumed its start tag.
///
/// `base` supplies the body properties inherited from the slide layout or master
/// and `template` the text properties of the placeholder's role.
pub(crate) fn parse_tx_body(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    base: Option<&BodyOverlay>,
    template: Option<&TemplateText>,
) -> Result<TextBody, PptxError> {
    let mut body = TextBody::default();
    if let Some(base) = base {
        base.apply(&mut body);
    }
    let mut body_overlay = BodyOverlay::default();
    let mut counters = BulletCounters::default();
    ctx.body_text_shadow = None;
    ctx.body_text_reflection = None;
    // The shape's own `a:lstStyle` refines the levels it inherits.
    let mut template = template.cloned();
    let mut list_style = TemplateText::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "bodyPr" => {
                    parse_body_properties(reader, ctx, &element, true, &mut body_overlay)?;
                }
                "lstStyle" => {
                    let over = parse_level_styles(reader, ctx)?;
                    template = Some(match template {
                        Some(base) => base.merged_with(&over),
                        None => over.clone(),
                    });
                    list_style = over;
                }
                "p" => {
                    let paragraph = parse_paragraph(reader, ctx, &mut counters, template.as_ref())?;
                    body.blocks.push(Block::Paragraph(paragraph));
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                "bodyPr" => {
                    parse_body_properties(reader, ctx, &element, false, &mut body_overlay)?;
                }
                "p" => body.blocks.push(Block::Paragraph(Paragraph::default())),
                _ => {}
            },
            quick_xml::events::Event::End(_) => {
                body_overlay.apply(&mut body);
                apply_autofit_scale(&mut body);
                body.text_shadow = ctx.body_text_shadow.take();
                body.text_reflection = ctx.body_text_reflection.take();
                body.list_style = list_style;
                if ctx.conflicting_text_shadows > 0 {
                    let conflicts = std::mem::take(&mut ctx.conflicting_text_shadows);
                    ctx.warn(
                        DiagnosticCode::Approximation,
                        format!(
                            "{conflicts} text run(s) carry a shadow that differs from the body's; one shadow is used for the whole body"
                        ),
                    );
                }
                if ctx.conflicting_text_reflections > 0 {
                    let conflicts = std::mem::take(&mut ctx.conflicting_text_reflections);
                    ctx.warn(
                        DiagnosticCode::Approximation,
                        format!(
                            "{conflicts} text run(s) carry a reflection that differs from the body's; one reflection is used for the whole body"
                        ),
                    );
                }
                return Ok(body);
            }
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:txBody has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Read a template placeholder's `p:txBody`: only its `a:bodyPr` declarations
/// and `a:lstStyle` matter, since prompt text is never drawn.
pub(crate) fn parse_placeholder_body(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<(BodyOverlay, Option<TemplateText>), PptxError> {
    let mut overlay = BodyOverlay::default();
    let mut list_style = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "bodyPr" => {
                    parse_body_properties(reader, ctx, &element, true, &mut overlay)?;
                }
                "lstStyle" => list_style = Some(parse_level_styles(reader, ctx)?),
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                "bodyPr" => {
                    parse_body_properties(reader, ctx, &element, false, &mut overlay)?;
                }
                "lstStyle" => list_style = Some(TemplateText::default()),
                _ => {}
            },
            quick_xml::events::Event::End(_) => {
                return Ok((overlay, list_style.filter(|style| !style.is_empty())));
            }
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:txBody has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// A `a:normAutofit` carries the font scale and line-spacing reduction that
/// PowerPoint settled on and renders as-is, so the body is scaled once here
/// instead of being shrunk again by the layout.
fn read_norm_autofit(element: &quick_xml::events::BytesStart<'_>, overlay: &mut BodyOverlay) {
    overlay.autofit = Some(Autofit::None);
    if let Some(scale) = attr_f64(element, "fontScale") {
        overlay.font_scale = Some((scale / 100_000.0).clamp(0.05, 1.0));
    }
    if let Some(reduction) = attr_f64(element, "lnSpcReduction") {
        overlay.spacing_reduction = Some((reduction / 100_000.0).clamp(0.0, 0.9));
    }
}

/// Apply the font scale and line-spacing reduction saved for this body.
fn apply_autofit_scale(body: &mut TextBody) {
    let scale = body.font_scale;
    let reduction = body.spacing_reduction;
    if (scale - 1.0).abs() < 1e-9 && reduction <= 0.0 {
        return;
    }
    if (scale - 1.0).abs() >= 1e-9 {
        scale_blocks(&mut body.blocks, scale);
    }
    reduce_line_spacing(&mut body.blocks, reduction);
}

fn scale_blocks(blocks: &mut [Block], scale: f64) {
    for block in blocks {
        scale_block(block, scale);
    }
}

fn scale_block(block: &mut Block, scale: f64) {
    match block {
        Block::Paragraph(paragraph) => {
            paragraph.style.space_before = scale_twips(paragraph.style.space_before, scale);
            paragraph.style.space_after = scale_twips(paragraph.style.space_after, scale);
            paragraph.style.line_spacing = match paragraph.style.line_spacing {
                LineSpacing::Exact(value) => LineSpacing::Exact(scale_twips(value, scale)),
                LineSpacing::AtLeast(value) => LineSpacing::AtLeast(scale_twips(value, scale)),
                other => other,
            };
            for inline in &mut paragraph.runs {
                scale_inline(inline, scale);
            }
            if let Some(mark) = paragraph.mark.as_mut() {
                mark.size = scale_font_size(mark.size, scale);
            }
        }
        Block::Table(table) => {
            for row in &mut table.rows {
                for cell in &mut row.cells {
                    scale_blocks(&mut cell.blocks, scale);
                }
            }
        }
        Block::Row(row) => {
            for cell in &mut row.cells {
                scale_blocks(&mut cell.blocks, scale);
            }
        }
        Block::Columns(columns) => {
            scale_blocks(&mut columns.blocks, scale);
        }
        Block::Floating(floating) => scale_block(&mut floating.block, scale),
        _ => {}
    }
}

fn scale_inline(inline: &mut Inline, scale: f64) {
    match inline {
        Inline::Text(run) => run.style.size = scale_font_size(run.style.size, scale),
        Inline::Link(link) => {
            for inner in &mut link.runs {
                scale_inline(inner, scale);
            }
        }
        _ => {}
    }
}

/// PowerPoint rounds an auto-fit font size to a whole point.
fn scale_font_size(value: Twips, scale: f64) -> Twips {
    let points = (value.0 as f64 / 20.0 * scale).round().max(0.5);
    Twips::from_pt(points)
}

fn scale_twips(value: Twips, scale: f64) -> Twips {
    Twips::new((value.0 as f64 * scale).round() as i64)
}

/// `lnSpcReduction` removes a fraction of the line spacing a paragraph asks
/// for: a proportional spacing scales, an exact one shrinks, and single
/// spacing becomes a multiple.
fn reduce_line_spacing(blocks: &mut [Block], reduction: f64) {
    if reduction <= 0.0 {
        return;
    }
    for block in blocks {
        match block {
            Block::Paragraph(paragraph) => {
                let next = match paragraph.style.line_spacing {
                    LineSpacing::Single => LineSpacing::MultipleEm(1.0 - reduction),
                    LineSpacing::Multiple(value) => {
                        LineSpacing::Multiple((value - reduction).max(0.1))
                    }
                    LineSpacing::MultipleEm(value) => {
                        LineSpacing::MultipleEm((value - reduction).max(0.1))
                    }
                    LineSpacing::Exact(value) => {
                        LineSpacing::Exact(scale_twips(value, 1.0 - reduction))
                    }
                    LineSpacing::AtLeast(value) => {
                        LineSpacing::AtLeast(scale_twips(value, 1.0 - reduction))
                    }
                    other => other,
                };
                // Auto-fit line reduction shrinks the text area; it is not a
                // paragraph spacing choice, so the layout must not scale
                // percentage spacing by the reduced multiple.
                if let LineSpacing::MultipleEm(factor) = next
                    && factor.is_finite()
                    && factor > 0.0
                {
                    if let Some(lines) = paragraph.style.space_before_lines {
                        paragraph.style.space_before_lines = Some(lines / factor);
                    }
                    if let Some(lines) = paragraph.style.space_after_lines {
                        paragraph.style.space_after_lines = Some(lines / factor);
                    }
                }
                paragraph.style.line_spacing = next;
            }
            Block::Table(table) => {
                for row in &mut table.rows {
                    for cell in &mut row.cells {
                        reduce_line_spacing(&mut cell.blocks, reduction);
                    }
                }
            }
            Block::Row(row) => {
                for cell in &mut row.cells {
                    reduce_line_spacing(&mut cell.blocks, reduction);
                }
            }
            Block::Columns(columns) => {
                reduce_line_spacing(&mut columns.blocks, reduction);
            }
            Block::Floating(floating) => {
                reduce_line_spacing(std::slice::from_mut(&mut floating.block), reduction);
            }
            _ => {}
        }
    }
}

fn parse_body_properties(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
    overlay: &mut BodyOverlay,
) -> Result<(), PptxError> {
    if let Some(value) = attr_f64(element, "lIns") {
        overlay.left = Some(emu_to_mm(value as i64));
    }
    if let Some(value) = attr_f64(element, "tIns") {
        overlay.top = Some(emu_to_mm(value as i64));
    }
    if let Some(value) = attr_f64(element, "rIns") {
        overlay.right = Some(emu_to_mm(value as i64));
    }
    if let Some(value) = attr_f64(element, "bIns") {
        overlay.bottom = Some(emu_to_mm(value as i64));
    }
    if let Some(anchor) = attr(element, "anchor") {
        overlay.anchor = Some(match anchor.as_str() {
            "ctr" => VerticalAlign::Center,
            "b" => VerticalAlign::Bottom,
            "just" | "dist" => {
                ctx.approximated_anchors += 1;
                VerticalAlign::Top
            }
            _ => VerticalAlign::Top,
        });
    }
    if attr(element, "wrap").as_deref() == Some("none") {
        overlay.wrap = Some(BoxWrap::NoWrap);
    }
    if let Some(vertical) = attr(element, "vert")
        && vertical != "horz"
    {
        overlay.writing_mode = Some(match vertical.as_str() {
            "vert" => WritingMode::Vert90,
            "vert270" => WritingMode::Vert270,
            "eaVert" => WritingMode::EastAsianVertical,
            _ => {
                ctx.approximated_writing_modes += 1;
                WritingMode::Horizontal
            }
        });
    }
    if let Some(columns) = attr_u64(element, "numCol") {
        overlay.columns = Some(u16::try_from(columns).unwrap_or(1).clamp(1, 16));
    }
    // WordArt text is fitted to its shape box and may be warped by the
    // `a:prstTxWarp` child.
    let from_wordart = attr(element, "fromWordArt")
        .is_some_and(|value| value.eq_ignore_ascii_case("1") || value.eq_ignore_ascii_case("true"));
    if from_wordart {
        overlay.wordart = Some(WordArt::Plain);
    }
    if !has_children {
        return Ok(());
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "noAutofit" => overlay.autofit = Some(Autofit::None),
                "normAutofit" => read_norm_autofit(&child, overlay),
                "spAutoFit" => overlay.autofit = Some(Autofit::Grow),
                "prstTxWarp" => {
                    if let Some(wordart) = read_tx_warp(&child, ctx, from_wordart) {
                        overlay.wordart = Some(wordart);
                    }
                    skip_element(reader, &child)?;
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "noAutofit" => overlay.autofit = Some(Autofit::None),
                "normAutofit" => read_norm_autofit(&child, overlay),
                "spAutoFit" => overlay.autofit = Some(Autofit::Grow),
                "prstTxWarp" => {
                    if let Some(wordart) = read_tx_warp(&child, ctx, from_wordart) {
                        overlay.wordart = Some(wordart);
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:bodyPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// The WordArt fit/warp a `a:prstTxWarp` declares.
///
/// Only shapes marked `fromWordArt` are fitted to their box. `textNoShape`
/// is an ordinary text box; the three modelled presets fill the box (with an
/// approximation for the slants), and other presets fall back to a plain fill
/// and are reported as an unmodelled warp.
fn read_tx_warp(
    element: &quick_xml::events::BytesStart<'_>,
    ctx: &mut ParseCtx,
    from_wordart: bool,
) -> Option<WordArt> {
    let preset = attr(element, "prst").unwrap_or_default();
    if preset.is_empty() || preset == "textNoShape" {
        return from_wordart.then_some(WordArt::Plain);
    }
    if !from_wordart {
        ctx.text_warps += 1;
        return None;
    }
    match preset.as_str() {
        "textPlain" => Some(WordArt::Plain),
        "textSlantUp" => Some(WordArt::SlantUp),
        "textFadeUp" => Some(WordArt::FadeUp),
        _ => {
            ctx.text_warps += 1;
            Some(WordArt::Plain)
        }
    }
}

fn parse_paragraph(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    counters: &mut BulletCounters,
    template: Option<&TemplateText>,
) -> Result<Paragraph, PptxError> {
    let mut draft = ParaDraft::default();
    resolve_paragraph(&mut draft, ctx, template);
    let mut runs: Vec<Inline> = Vec::new();
    // `a:endParaRPr` styles the paragraph mark; an empty paragraph's line is
    // as tall as that mark rather than the body's default size.
    let mut end_mark: Option<RunOverlay> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "pPr" => {
                    parse_para_props(reader, ctx, &element, true, &mut draft)?;
                    resolve_paragraph(&mut draft, ctx, template);
                }
                "r" => {
                    let mut run_shadow = None;
                    let mut run_reflection = None;
                    if let Some(inline) = parse_run(
                        reader,
                        ctx,
                        draft.default_run.as_ref(),
                        draft.size_declared,
                        &mut run_shadow,
                        &mut run_reflection,
                    )? {
                        runs.push(inline);
                    }
                    record_text_shadow(ctx, run_shadow.or(draft.shadow.clone()));
                    record_text_reflection(ctx, run_reflection.or(draft.reflection.clone()));
                }
                "br" => {
                    // The line break carries its own run properties; without
                    // them a trailing break would size its empty line like the
                    // body default instead of the neighbouring text.
                    let mut overlay = RunOverlay::default();
                    loop {
                        match reader.read_event().map_err(xml_error)? {
                            quick_xml::events::Event::Start(child) => {
                                if child.local_name().as_ref() == "rPr" {
                                    parse_run_props(reader, ctx, &child, true, &mut overlay)?;
                                } else {
                                    skip_element(reader, &child)?;
                                }
                            }
                            quick_xml::events::Event::Empty(child) => {
                                if child.local_name().as_ref() == "rPr" {
                                    parse_run_props(reader, ctx, &child, false, &mut overlay)?;
                                }
                            }
                            quick_xml::events::Event::End(_) => break,
                            quick_xml::events::Event::Eof => {
                                return Err(PptxError::Structure("a:br has no end tag".to_owned()));
                            }
                            _ => {}
                        }
                    }
                    let mut style = draft
                        .default_run
                        .clone()
                        .unwrap_or_else(|| default_text_style(ctx));
                    overlay.apply(&mut style);
                    ctx.text_shadow = None;
                    ctx.text_reflection = None;
                    runs.push(Inline::Text(TextRun::new("\n", style)));
                }
                "endParaRPr" => {
                    let mut overlay = RunOverlay::default();
                    parse_run_props(reader, ctx, &element, true, &mut overlay)?;
                    end_mark = Some(overlay);
                    // The mark's effect list does not apply to any run.
                    ctx.text_shadow = None;
                    ctx.text_reflection = None;
                }
                "fld" => {
                    // A field (such as the slide number) stores the text
                    // PowerPoint last showed in its `a:t`; draw that cached
                    // value as a plain run instead of re-evaluating the field.
                    let mut run_shadow = None;
                    let mut run_reflection = None;
                    if let Some(inline) = parse_run(
                        reader,
                        ctx,
                        draft.default_run.as_ref(),
                        draft.size_declared,
                        &mut run_shadow,
                        &mut run_reflection,
                    )? {
                        runs.push(inline);
                    }
                    record_text_shadow(ctx, run_shadow.or(draft.shadow.clone()));
                    record_text_reflection(ctx, run_reflection.or(draft.reflection.clone()));
                    ctx.cached_fields += 1;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => {
                // PowerPoint writes a level-only paragraph as `<a:pPr lvl="1"/>`,
                // so the empty form has to inherit the level's defaults too.
                if element.local_name().as_ref() == "pPr" {
                    parse_para_props(reader, ctx, &element, false, &mut draft)?;
                    resolve_paragraph(&mut draft, ctx, template);
                }
                if element.local_name().as_ref() == "br" {
                    let style = draft
                        .default_run
                        .clone()
                        .unwrap_or_else(|| default_text_style(ctx));
                    runs.push(Inline::Text(TextRun::new("\n", style)));
                }
                if element.local_name().as_ref() == "endParaRPr" {
                    let mut overlay = RunOverlay::default();
                    parse_run_props(reader, ctx, &element, false, &mut overlay)?;
                    end_mark = Some(overlay);
                    ctx.text_shadow = None;
                    ctx.text_reflection = None;
                }
            }
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:p has no end tag".to_owned()));
            }
            _ => {}
        }
    }

    if !runs.is_empty()
        && let Some(marker) = bullet_marker(draft.bullet.as_ref(), draft.level, counters, ctx)
    {
        // The marker is its own run and takes the paragraph's text formatting as
        // its base, so a `buSzPct` is a share of the text size it sits next to.
        let base = runs
            .iter()
            .find_map(|inline| match inline {
                Inline::Text(run) if !run.text.is_empty() => Some(run.style.clone()),
                _ => None,
            })
            .or_else(|| draft.default_run.clone())
            .unwrap_or_else(|| default_text_style(ctx));
        let mut style = base;
        // `a:buFont`, `a:buClr` and the bullet size belong to the marker, not to
        // the text that follows the tab.
        apply_bullet_style(&draft.bullet_style, &mut style);
        // The marker occupies the hanging indent and a tab moves the text to the
        // paragraph's left indent, which is where the tab stop is placed.
        if draft.style.left_indent > Twips::ZERO && draft.style.tabs.is_empty() {
            draft.style.tabs.push(TabStop::new(
                draft.style.left_indent,
                TabAlign::Left,
                TabLeader::None,
            ));
        }
        runs.insert(0, Inline::Text(TextRun::new(marker, style)));
    }
    if draft.style.left_indent.0 + draft.style.first_line_indent.0 < 0 {
        // A marker must not start left of the box.
        draft.style.first_line_indent = -draft.style.left_indent;
    }
    let mark = if let Some(overlay) = end_mark {
        let mut style = draft
            .default_run
            .clone()
            .unwrap_or_else(|| default_text_style(ctx));
        overlay.apply(&mut style);
        Some(style)
    } else {
        draft.default_run
    };
    Ok(Paragraph {
        style: draft.style,
        runs,
        heading_level: None,
        anchor: None,
        // An empty text paragraph still occupies a line, and its height is the
        // height of the paragraph mark, which takes the paragraph's run defaults.
        mark,
        numbering: None,
    })
}

/// Resolve `a:buFont@typeface` to a family name, following a theme reference.
fn bullet_typeface(
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
) -> Option<String> {
    let typeface = attr(element, "typeface")?;
    let typeface = typeface.trim();
    if typeface.is_empty() {
        return None;
    }
    if typeface.starts_with('+') {
        match ctx.theme.as_ref().and_then(|theme| theme.font(typeface)) {
            Some(name) => Some(name),
            None => {
                ctx.theme_font_runs += 1;
                None
            }
        }
    } else {
        Some(typeface.to_owned())
    }
}

/// Give the bullet marker its own font, colour and size.
fn apply_bullet_style(bullet: &BulletStyle, style: &mut TextStyle) {
    if let Some(typeface) = &bullet.typeface {
        // A symbol bullet (Wingdings and friends) lives in its own face; the
        // text fallbacks would only turn the code point into a box.
        style.family = FontFamily::new(typeface.clone());
    }
    if let Some(ref color) = bullet.color {
        style.color = color.clone();
    }
    if let Some(points) = bullet.size_points {
        style.size = Twips::from_pt(points);
    } else if let Some(percent) = bullet.size_percent {
        style.size = Twips::new((style.size.0 as f64 * percent).round() as i64);
    }
}

fn resolve_paragraph(draft: &mut ParaDraft, ctx: &ParseCtx, template: Option<&TemplateText>) {
    let empty = LevelStyle::default();
    let level = template
        .and_then(|template| template.level(draft.level))
        .unwrap_or(&empty);
    let mut style = ParaStyle::default();
    let mut run = default_text_style(ctx);
    level.paragraph.apply(&mut style);
    level.run.apply(&mut run);
    draft.paragraph.apply(&mut style);
    draft.run.apply(&mut run);
    // PowerPoint's single line spacing is the larger of the font's own line
    // height and 1.2 times the font size.
    if style.line_spacing == LineSpacing::Single {
        style.line_spacing = LineSpacing::MultipleEm(1.0);
    }
    draft.style = style;
    draft.default_run = Some(run);
    draft.size_declared = level.run.size.is_some() || draft.run.size.is_some();
    draft.bullet = draft.own_bullet.clone().or_else(|| level.bullet.clone());
    let mut bullet_style = level.bullet_style.clone();
    bullet_style.overlay_from(&draft.own_bullet_style);
    draft.bullet_style = bullet_style;
    draft.shadow = draft.own_shadow.clone().or(level.shadow.clone());
    draft.reflection = draft.own_reflection.clone().or(level.reflection.clone());
}

/// Keep the first shadow a body's runs declare and count the ones that differ.
fn record_text_shadow(ctx: &mut ParseCtx, shadow: Option<Shadow>) {
    let Some(shadow) = shadow else {
        return;
    };
    match &ctx.body_text_shadow {
        None => ctx.body_text_shadow = Some(shadow),
        Some(existing) if *existing != shadow => ctx.conflicting_text_shadows += 1,
        _ => {}
    }
}

fn record_text_reflection(ctx: &mut ParseCtx, reflection: Option<Reflection>) {
    let Some(reflection) = reflection else {
        return;
    };
    match &ctx.body_text_reflection {
        None => ctx.body_text_reflection = Some(reflection),
        Some(existing) if *existing != reflection => ctx.conflicting_text_reflections += 1,
        _ => {}
    }
}

/// Build the marker text (including its tab) for a bulleted paragraph.
/// Internal marker-tab character that a generated list marker carries; the
/// layout turns it into a tab that keeps the list marker's fixed step.
pub(crate) const MARKER_TAB: char = '\u{001F}';

fn bullet_marker(
    bullet: Option<&Bullet>,
    level: u8,
    counters: &mut BulletCounters,
    ctx: &mut ParseCtx,
) -> Option<String> {
    match bullet? {
        Bullet::None => None,
        Bullet::Char(character) if character.is_empty() => None,
        Bullet::Char(character) => Some(format!("{character}{MARKER_TAB}")),
        Bullet::AutoNum { scheme, start } => {
            let count = counters.next(level);
            let number = start.saturating_sub(1) + count;
            Some(format!("{}{MARKER_TAB}", auto_number(scheme, number, ctx)))
        }
    }
}

const ROMAN: [(usize, &str); 13] = [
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
];

/// Format an automatic number in the requested DrawingML scheme.
fn auto_number(scheme: &str, value: usize, ctx: &mut ParseCtx) -> String {
    match scheme {
        "arabicPeriod" => format!("{value}."),
        "arabicParenR" => format!("{value})"),
        "arabicPlain" => format!("{value}"),
        "romanUcPeriod" => format!("{}.", roman(value).to_uppercase()),
        "romanLcPeriod" => format!("{}.", roman(value)),
        "alphaUcPeriod" => format!("{}.", alpha(value).to_uppercase()),
        "alphaLcPeriod" => format!("{}.", alpha(value)),
        "alphaUcParenR" => format!("{})", alpha(value).to_uppercase()),
        "alphaLcParenR" => format!("{})", alpha(value)),
        "alphaLcParenBoth" => format!("({})", alpha(value)),
        "alphaUcParenBoth" => format!("({})", alpha(value).to_uppercase()),
        other => {
            ctx.unsupported_bullets.insert(other.to_owned());
            format!("{value}.")
        }
    }
}

fn roman(value: usize) -> String {
    let mut remaining = value;
    let mut text = String::new();
    for (amount, numeral) in ROMAN {
        while remaining >= amount {
            text.push_str(numeral);
            remaining -= amount;
        }
    }
    if text.is_empty() {
        value.to_string()
    } else {
        text
    }
}

fn alpha(mut value: usize) -> String {
    if value == 0 {
        return String::new();
    }
    let mut letters = Vec::new();
    while value > 0 {
        let index = (value - 1) % 26;
        letters.push(char::from(b'a' + index as u8));
        value = (value - 1) / 26;
    }
    letters.iter().rev().collect()
}

fn parse_para_props(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
    draft: &mut ParaDraft,
) -> Result<(), PptxError> {
    if let Some(level) = attr_u64(element, "lvl") {
        draft.level = u8::try_from(level).unwrap_or(0).min(8);
    }
    if let Some(margin) = attr_f64(element, "marL") {
        draft.paragraph.left_indent = Some(Twips::from_mm(emu_to_mm(margin as i64)));
    }
    if let Some(indent) = attr_f64(element, "indent") {
        draft.paragraph.first_line_indent = Some(Twips::from_mm(emu_to_mm(indent as i64)));
    }
    if let Some(align) = attr(element, "algn") {
        draft.paragraph.align = Some(match align.as_str() {
            "ctr" => Align::Center,
            "r" => Align::Right,
            "just" => Align::Justify,
            "dist" | "thaiDist" => {
                ctx.distributed_paragraphs += 1;
                Align::Justify
            }
            _ => Align::Left,
        });
    }
    if !has_children {
        return Ok(());
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "lnSpc" => {
                    if let Some(spacing) = parse_line_spacing(reader, &child, true)? {
                        draft.paragraph.line_spacing = Some(spacing);
                    }
                }
                "spcBef" => {
                    if let Some(spacing) = parse_paragraph_space(reader, ctx, &child, true)? {
                        apply_paragraph_space(&mut draft.paragraph, true, spacing);
                    }
                }
                "spcAft" => {
                    if let Some(spacing) = parse_paragraph_space(reader, ctx, &child, true)? {
                        apply_paragraph_space(&mut draft.paragraph, false, spacing);
                    }
                }
                "buNone" => {
                    draft.own_bullet = Some(Bullet::None);
                    skip_element(reader, &child)?;
                }
                "buChar" => {
                    draft.own_bullet = char_bullet(&child);
                    skip_element(reader, &child)?;
                }
                "buAutoNum" => {
                    draft.own_bullet = auto_num_bullet(&child);
                    skip_element(reader, &child)?;
                }
                "buBlip" => {
                    ctx.bullet_pictures += 1;
                    draft.own_bullet = Some(Bullet::None);
                    skip_element(reader, &child)?;
                }
                "buFont" => {
                    draft.own_bullet_style.typeface = bullet_typeface(ctx, &child);
                    skip_element(reader, &child)?;
                }
                "buClr" => {
                    draft.own_bullet_style.color = crate::shape::parse_first_color(reader, ctx)?;
                }
                "buSzPct" => {
                    if let Some(value) = attr_f64(&child, "val") {
                        draft.own_bullet_style.size_percent =
                            Some((value / 100_000.0).clamp(0.05, 5.0));
                        draft.own_bullet_style.size_points = None;
                    }
                    skip_element(reader, &child)?;
                }
                "buSzPts" => {
                    if let Some(value) = attr_f64(&child, "val") {
                        draft.own_bullet_style.size_points =
                            Some((value / 100.0).clamp(1.0, 400.0));
                    }
                    skip_element(reader, &child)?;
                }
                "buFontTx" => {
                    draft.own_bullet_style.typeface = None;
                    skip_element(reader, &child)?;
                }
                "buClrTx" => {
                    draft.own_bullet_style.color = None;
                    skip_element(reader, &child)?;
                }
                "buSzTx" => {
                    draft.own_bullet_style.size_percent = None;
                    draft.own_bullet_style.size_points = None;
                    skip_element(reader, &child)?;
                }
                "tabLst" => {
                    let tabs = parse_tab_list(reader)?;
                    draft.paragraph.tabs = Some(tabs);
                }
                "defRPr" => {
                    parse_run_props(reader, ctx, &child, true, &mut draft.run)?;
                    if let Some(shadow) = ctx.text_shadow.take() {
                        draft.own_shadow = Some(shadow);
                    }
                    if let Some(reflection) = ctx.text_reflection.take() {
                        draft.own_reflection = Some(reflection);
                    }
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "buNone" => draft.own_bullet = Some(Bullet::None),
                "buChar" => draft.own_bullet = char_bullet(&child),
                "buAutoNum" => draft.own_bullet = auto_num_bullet(&child),
                "buBlip" => {
                    ctx.bullet_pictures += 1;
                    draft.own_bullet = Some(Bullet::None);
                }
                "buFont" => draft.own_bullet_style.typeface = bullet_typeface(ctx, &child),
                "buClr" => {
                    draft.own_bullet_style.color = crate::shape::parse_first_color(reader, ctx)?;
                }
                "buSzPct" => {
                    if let Some(value) = attr_f64(&child, "val") {
                        draft.own_bullet_style.size_percent =
                            Some((value / 100_000.0).clamp(0.05, 5.0));
                        draft.own_bullet_style.size_points = None;
                    }
                }
                "buSzPts" => {
                    if let Some(value) = attr_f64(&child, "val") {
                        draft.own_bullet_style.size_points =
                            Some((value / 100.0).clamp(1.0, 400.0));
                    }
                }
                "buFontTx" => draft.own_bullet_style.typeface = None,
                "buClrTx" => draft.own_bullet_style.color = None,
                "buSzTx" => {
                    draft.own_bullet_style.size_percent = None;
                    draft.own_bullet_style.size_points = None;
                }
                "defRPr" => {
                    parse_run_props(reader, ctx, &child, false, &mut draft.run)?;
                    if let Some(shadow) = ctx.text_shadow.take() {
                        draft.own_shadow = Some(shadow);
                    }
                    if let Some(reflection) = ctx.text_reflection.take() {
                        draft.own_reflection = Some(reflection);
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:pPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// The first bullet character of a paragraph marker.
fn char_bullet(element: &quick_xml::events::BytesStart<'_>) -> Option<Bullet> {
    let character = attr(element, "char")?;
    Some(Bullet::Char(character.chars().next()?.to_string()))
}

fn auto_num_bullet(element: &quick_xml::events::BytesStart<'_>) -> Option<Bullet> {
    Some(Bullet::AutoNum {
        scheme: attr(element, "type").unwrap_or_else(|| "arabicPeriod".to_owned()),
        start: attr_u64(element, "startAt")
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(1),
    })
}

fn parse_line_spacing(
    reader: &mut XmlReader<'_>,
    _element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<LineSpacing>, PptxError> {
    if !has_children {
        return Ok(None);
    }
    let mut spacing = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) | quick_xml::events::Event::Empty(child) => {
                match child.local_name().as_ref() {
                    "spcPct" => {
                        if let Some(value) = attr_f64(&child, "val") {
                            // A share of PowerPoint's single line.
                            spacing = Some(LineSpacing::MultipleEm(value / 100_000.0));
                        }
                    }
                    "spcPts" => {
                        if let Some(value) = attr_f64(&child, "val") {
                            spacing = Some(LineSpacing::Exact(Twips::from_pt(value / 100.0)));
                        }
                    }
                    _ => {}
                }
            }
            quick_xml::events::Event::End(_) => return Ok(spacing),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:lnSpc has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Paragraph spacing as written: an absolute size or a share of the line.
enum ParagraphSpace {
    /// Points (`a:spcPts`).
    Points(Twips),
    /// Hundredths of a line (`a:spcPct`), the unit `space_*_lines` uses.
    Lines(f64),
}

/// Write a parsed paragraph spacing into the overlay's before or after slot.
fn apply_paragraph_space(paragraph: &mut ParaOverlay, before: bool, spacing: ParagraphSpace) {
    match spacing {
        ParagraphSpace::Points(points) => {
            if before {
                paragraph.space_before = Some(points);
                paragraph.space_before_lines = None;
            } else {
                paragraph.space_after = Some(points);
                paragraph.space_after_lines = None;
            }
        }
        ParagraphSpace::Lines(lines) => {
            if before {
                paragraph.space_before_lines = Some(lines);
                paragraph.space_before = None;
            } else {
                paragraph.space_after_lines = Some(lines);
                paragraph.space_after = None;
            }
        }
    }
}

fn parse_paragraph_space(
    reader: &mut XmlReader<'_>,
    _ctx: &mut ParseCtx,
    _element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<ParagraphSpace>, PptxError> {
    if !has_children {
        return Ok(None);
    }
    let mut spacing = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) | quick_xml::events::Event::Empty(child) => {
                match child.local_name().as_ref() {
                    "spcPts" => {
                        if let Some(value) = attr_f64(&child, "val") {
                            spacing = Some(ParagraphSpace::Points(Twips::from_pt(value / 100.0)));
                        }
                    }
                    "spcPct" => {
                        // `spcPct` is in thousandths of a percent; one line is
                        // a hundred hundredths, so the ratio converts directly
                        // into the layout's hundredths-of-a-line unit.
                        if let Some(value) = attr_f64(&child, "val") {
                            spacing = Some(ParagraphSpace::Lines(value / 1_000.0));
                        }
                    }
                    _ => {}
                }
            }
            quick_xml::events::Event::End(_) => return Ok(spacing),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "paragraph spacing has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

fn parse_tab_list(reader: &mut XmlReader<'_>) -> Result<Vec<TabStop>, PptxError> {
    let mut tabs = Vec::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) | quick_xml::events::Event::Empty(child) => {
                if child.local_name().as_ref() == "tab"
                    && let Some(position) = attr_f64(&child, "pos")
                {
                    let align = match attr(&child, "algn").as_deref() {
                        Some("ctr") => TabAlign::Center,
                        Some("r") => TabAlign::Right,
                        Some("dec") => TabAlign::Decimal,
                        _ => TabAlign::Left,
                    };
                    tabs.push(TabStop::new(
                        Twips::from_mm(emu_to_mm(position as i64)),
                        align,
                        TabLeader::None,
                    ));
                }
            }
            quick_xml::events::Event::End(_) => return Ok(tabs),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:tabLst has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_run(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    base: Option<&TextStyle>,
    base_declares_size: bool,
    shadow: &mut Option<Shadow>,
    reflection: &mut Option<Reflection>,
) -> Result<Option<Inline>, PptxError> {
    let mut run = RunOverlay::default();
    let mut explicit_size = false;
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "rPr" => {
                    if parse_run_props(reader, ctx, &element, true, &mut run)? {
                        explicit_size = true;
                    }
                    *shadow = ctx.text_shadow.take();
                    *reflection = ctx.text_reflection.take();
                }
                "t" => text.push_str(&crate::xml::read_text(reader)?),
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "rPr" {
                    if parse_run_props(reader, ctx, &element, false, &mut run)? {
                        explicit_size = true;
                    }
                    *shadow = ctx.text_shadow.take();
                    *reflection = ctx.text_reflection.take();
                }
            }
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:r has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    if !explicit_size && !base_declares_size {
        ctx.default_text_size_runs += 1;
    }
    let mut style = base.cloned().unwrap_or_else(|| default_text_style(ctx));
    run.apply(&mut style);
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Inline::Text(TextRun::new(text, style))))
    }
}

/// Parse `a:rPr`: its attributes and its children. Returns whether the size was
/// set explicitly.
fn parse_run_props(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
    run: &mut RunOverlay,
) -> Result<bool, PptxError> {
    let explicit_size = parse_run_attributes(ctx, element, run);
    apply_typeface(ctx, run, element, "latin");
    if !has_children {
        return Ok(explicit_size);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "solidFill" => {
                    if let Some(color) = crate::shape::parse_solid_fill(reader, ctx, &child, true)?
                    {
                        run.color = Some(color);
                    }
                }
                "latin" => {
                    apply_typeface(ctx, run, &child, "latin");
                    skip_element(reader, &child)?;
                }
                "ea" => {
                    apply_typeface(ctx, run, &child, "ea");
                    skip_element(reader, &child)?;
                }
                "cs" => {
                    apply_typeface(ctx, run, &child, "cs");
                    skip_element(reader, &child)?;
                }
                "highlight" => {
                    ctx.highlighted_runs += 1;
                    skip_element(reader, &child)?;
                }
                "hlinkClick" => {
                    ctx.skipped_run_links += 1;
                    apply_hyperlink_style(ctx, run);
                    skip_element(reader, &child)?;
                }
                "ln" => {
                    // A text outline is a line around the glyphs; only a solid
                    // colour is reproduced, gradients fall back to the fill.
                    if let Some(stroke) = crate::shape::parse_line(reader, ctx, &child, true)? {
                        match stroke.paint {
                            ofdbox_folio_ir::Paint::Color(color) => {
                                run.outline = Some(TextOutline {
                                    width: stroke.style.width,
                                    color,
                                });
                            }
                            _ => ctx.text_outline_runs += 1,
                        }
                    }
                }
                "effectLst" => {
                    if let Some(shadow) = crate::shape::parse_effect_list(reader, ctx, true)? {
                        ctx.text_shadow = Some(shadow);
                    }
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "latin" => apply_typeface(ctx, run, &child, "latin"),
                "ea" => apply_typeface(ctx, run, &child, "ea"),
                "cs" => apply_typeface(ctx, run, &child, "cs"),
                "highlight" => ctx.highlighted_runs += 1,
                "hlinkClick" => {
                    ctx.skipped_run_links += 1;
                    apply_hyperlink_style(ctx, run);
                }
                "ln" => {
                    if let Some(stroke) = crate::shape::parse_line(reader, ctx, &child, false)?
                        && let ofdbox_folio_ir::Paint::Color(color) = stroke.paint
                    {
                        run.outline = Some(TextOutline {
                            width: stroke.style.width,
                            color,
                        });
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(explicit_size),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:rPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Give a hyperlinked run PowerPoint's default hyperlink look: the theme's
/// hyperlink colour and an underline, unless the run declares its own.
fn apply_hyperlink_style(ctx: &ParseCtx, run: &mut RunOverlay) {
    if run.color.is_none() {
        run.color = crate::shape::scheme_color(ctx, "hlink");
    }
    if run.underline.is_none() {
        run.underline = Some(true);
    }
}

/// Apply the attributes of `a:rPr` to a run overlay.
fn parse_run_attributes(
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    run: &mut RunOverlay,
) -> bool {
    let mut explicit_size = false;
    if let Some(size) = attr_f64(element, "sz") {
        run.size = Some(Twips::from_pt(size / 100.0));
        explicit_size = true;
    }
    if let Some(value) = attr(element, "b") {
        run.bold = Some(is_on(&value));
    }
    if let Some(value) = attr(element, "i") {
        run.italic = Some(is_on(&value));
    }
    if let Some(value) = attr(element, "u") {
        run.underline = Some(value != "none");
    }
    if let Some(value) = attr(element, "strike") {
        run.strike = Some(value != "noStrike");
    }
    if let Some(value) = attr_f64(element, "baseline") {
        run.superscript = Some(value > 0.0);
        run.subscript = Some(value < 0.0);
        ctx.baseline_shifts += 1;
    }
    if let Some(value) = attr_f64(element, "spc") {
        // `spc` is a hundredth of a point, and may be negative.
        run.letter_spacing = Some(Twips::from_pt(value / 100.0));
    }
    if let Some(value) = attr(element, "cap")
        && value != "none"
    {
        ctx.small_caps_runs += 1;
    }
    explicit_size
}

/// Apply `a:latin`/`a:ea`/`a:cs` to the run overlay.
///
/// A theme reference (`+mn-lt`) resolves through the deck's theme; when it cannot
/// be resolved it is counted and left out.
fn apply_typeface(
    ctx: &mut ParseCtx,
    run: &mut RunOverlay,
    element: &quick_xml::events::BytesStart<'_>,
    role: &str,
) {
    let Some(typeface) = attr(element, "typeface") else {
        return;
    };
    let typeface = typeface.trim();
    if typeface.is_empty() {
        return;
    }
    let resolved = if typeface.starts_with('+') {
        match ctx.theme.as_ref().and_then(|theme| theme.font(typeface)) {
            Some(name) => name,
            None => {
                ctx.theme_font_runs += 1;
                return;
            }
        }
    } else {
        typeface.to_owned()
    };
    if role == "latin" {
        run.family = Some(resolved);
        return;
    }
    if !run.fallbacks.contains(&resolved) {
        run.fallbacks.push(resolved);
    }
}

/// Interpret an `ST_OnOff` attribute value.
fn is_on(value: &str) -> bool {
    matches!(value.trim(), "1" | "true" | "on")
}

#[cfg(test)]
mod tests {
    use super::{auto_number, parse_tx_body};
    use crate::shape::ParseCtx;
    use crate::xml::XmlReader;
    use ofdbox_folio_ir::{
        Align, Autofit, Block, BoxWrap, Inline, LineSpacing, Rgba, Twips, VerticalAlign, WordArt,
    };

    fn parse(fragment: &str) -> (super::TextBody, ParseCtx) {
        let mut reader = XmlReader::from_str(fragment);
        reader.read_event().expect("start");
        let mut ctx = ParseCtx::default();
        let body = parse_tx_body(&mut reader, &mut ctx, None, None).expect("parse");
        (body, ctx)
    }

    fn template(fragment: &str) -> super::TemplateText {
        let mut reader = XmlReader::from_str(fragment);
        reader.read_event().expect("start");
        let mut ctx = ParseCtx::default();
        super::parse_tx_styles(&mut reader, &mut ctx)
            .expect("parse")
            .body
    }

    fn parse_with_template(
        fragment: &str,
        template: &super::TemplateText,
    ) -> (super::TextBody, ParseCtx) {
        let mut reader = XmlReader::from_str(fragment);
        reader.read_event().expect("start");
        let mut ctx = ParseCtx::default();
        let body = parse_tx_body(&mut reader, &mut ctx, None, Some(template)).expect("parse");
        (body, ctx)
    }

    fn paragraph_text(body: &super::TextBody, index: usize) -> String {
        match &body.blocks[index] {
            Block::Paragraph(paragraph) => paragraph
                .runs
                .iter()
                .filter_map(|inline| match inline {
                    Inline::Text(run) => Some(run.text.as_str()),
                    _ => None,
                })
                .collect(),
            other => panic!("expected a paragraph, got {other:?}"),
        }
    }

    const THEME: &str = r#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
        <a:themeElements><a:fontScheme name="Office">
          <a:majorFont><a:latin typeface="Calibri Light"/><a:ea typeface=""/><a:cs typeface=""/>
            <a:font script="Hans" typeface="Microsoft YaHei"/></a:majorFont>
          <a:minorFont><a:latin typeface="Calibri"/><a:ea typeface=""/><a:cs typeface=""/>
            <a:font script="Hans" typeface="Microsoft YaHei"/></a:minorFont>
        </a:fontScheme></a:themeElements></a:theme>"#;

    #[test]
    fn text_without_a_face_takes_the_theme_faces_including_east_asian() {
        let mut reader = XmlReader::from_str(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:t>字形</a:t></a:r></a:p></p:txBody>"#,
        );
        reader.read_event().expect("start");
        let mut ctx = ParseCtx {
            theme: Some(std::sync::Arc::new(
                crate::theme::Theme::parse(THEME).expect("theme"),
            )),
            ..ParseCtx::default()
        };
        let body = parse_tx_body(&mut reader, &mut ctx, None, None).expect("parse");
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a run");
        };
        assert_eq!(run.style.family.name, "Calibri");
        // The East Asian face is what draws the Chinese characters.
        assert_eq!(
            run.style.family.fallback,
            vec!["Microsoft YaHei".to_owned()]
        );
    }

    #[test]
    fn wordart_bodies_declare_their_fit_and_warp() {
        let (slant, _) = parse(
            r#"<p:txBody><a:bodyPr wrap="none" fromWordArt="1"><a:prstTxWarp prst="textSlantUp"><a:avLst><a:gd name="adj" fmla="val 32056"/></a:avLst></a:prstTxWarp></a:bodyPr><a:lstStyle/>
                 <a:p><a:r><a:t>Guide</a:t></a:r></a:p></p:txBody>"#,
        );
        assert_eq!(slant.wordart, Some(WordArt::SlantUp));
        let (plain, _) = parse(
            r#"<p:txBody><a:bodyPr wrap="none" fromWordArt="1"><a:prstTxWarp prst="textPlain"/></a:bodyPr><a:lstStyle/><a:p><a:r><a:t>Plain</a:t></a:r></a:p></p:txBody>"#,
        );
        assert_eq!(plain.wordart, Some(WordArt::Plain));
        let (fade, _) = parse(
            r#"<p:txBody><a:bodyPr wrap="none" fromWordArt="1"><a:prstTxWarp prst="textFadeUp"/></a:bodyPr><a:lstStyle/><a:p/></p:txBody>"#,
        );
        assert_eq!(fade.wordart, Some(WordArt::FadeUp));
        // `textNoShape` on an ordinary text body is not WordArt.
        let (normal, _) = parse(
            r#"<p:txBody><a:bodyPr><a:prstTxWarp prst="textNoShape"/></a:bodyPr><a:lstStyle/><a:p/></p:txBody>"#,
        );
        assert_eq!(normal.wordart, None);
    }

    #[test]
    fn a_text_reflection_is_read_for_the_whole_body() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr lang="en-US" sz="3600"><a:effectLst>
                   <a:reflection stA="40000" dist="12700"/>
                 </a:effectLst></a:rPr><a:t>Reflect</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let reflection = body.text_reflection.expect("reflection");
        assert!((reflection.opacity - 0.4).abs() < 1e-9);
        assert!((reflection.distance - 25.4 / 72.0).abs() < 1e-6);
    }

    #[test]
    fn a_text_glow_is_approximated_by_a_zero_offset_shadow() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr lang="en-US" sz="3600"><a:effectLst>
                   <a:glow rad="12700"><a:srgbClr val="FF0000"><a:alpha val="50000"/></a:srgbClr></a:glow>
                 </a:effectLst></a:rPr><a:t>Glow</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let shadow = body.text_shadow.expect("glow shadow");
        assert_eq!(shadow.color, Rgba::new(255, 0, 0, 128));
        assert_eq!(shadow.offset, (0.0, 0.0));
        assert!((shadow.blur - 25.4 / 72.0).abs() < 1e-6);
    }

    #[test]
    fn a_run_outline_is_read_from_its_line_element() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr lang="en-US" sz="3600" b="1"><a:ln w="12700"><a:solidFill><a:srgbClr val="000000"/></a:solidFill><a:round/></a:ln><a:solidFill><a:srgbClr val="FF6600"/></a:solidFill></a:rPr><a:t>Outline</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a run");
        };
        let outline = run.style.outline.as_ref().expect("outline");
        assert!(
            (outline.width - 0.352_777_8).abs() < 1e-4,
            "{}",
            outline.width
        );
        assert_eq!(outline.color, Rgba::from_rgb(0, 0, 0));
        assert_eq!(run.style.color, Rgba::from_rgb(255, 102, 0));
    }

    #[test]
    fn a_line_break_keeps_its_run_size_and_a_hyperlink_is_underlined() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr sz="1500"/><a:t>a</a:t></a:r>
                   <a:br><a:rPr sz="2000"/></a:br>
                   <a:r><a:rPr sz="1500"><a:hlinkClick r:id="rId2"/></a:rPr><a:t>link</a:t></a:r>
                 </a:p></p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(line_break) = &paragraph.runs[1] else {
            panic!("expected the line break run");
        };
        assert_eq!(line_break.text, "\n");
        assert_eq!(line_break.style.size, Twips::from_pt(20.0));
        let Inline::Text(link) = &paragraph.runs[2] else {
            panic!("expected the hyperlink run");
        };
        assert!(link.style.underline);
    }

    #[test]
    fn an_end_paragraph_mark_sets_the_empty_line_size() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:pPr/><a:endParaRPr lang="en-US" sz="2400"/></a:p></p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let mark = paragraph.mark.as_ref().expect("mark");
        assert_eq!(mark.size, Twips::from_pt(24.0));
    }

    #[test]
    fn percentage_paragraph_spacing_becomes_a_share_of_the_line() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr><a:spcBef><a:spcPct val="20000"/></a:spcBef><a:spcAft><a:spcPct val="5000"/></a:spcAft></a:pPr><a:r><a:t>x</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(paragraph.style.space_before_lines, Some(20.0));
        assert_eq!(paragraph.style.space_after_lines, Some(5.0));
        assert_eq!(paragraph.style.space_before, Twips::ZERO);
        assert_eq!(paragraph.style.space_after, Twips::ZERO);
    }

    #[test]
    fn body_properties_map_onto_the_box() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr lIns="0" tIns="0" rIns="0" bIns="0" anchor="ctr" wrap="none" numCol="2">
                 <a:normAutofit/></a:bodyPr><a:lstStyle/><a:p/></p:txBody>"#,
        );
        assert_eq!(body.insets.left, 0.0);
        assert_eq!(body.anchor, VerticalAlign::Center);
        assert_eq!(body.wrap, BoxWrap::NoWrap);
        // A `normAutofit` is applied from its saved scale, so the box is not
        // asked to shrink the text again.
        assert_eq!(body.autofit, Autofit::None);
        assert_eq!(body.font_scale, 1.0);
        assert_eq!(body.columns, 2);
        assert_eq!(body.blocks.len(), 1);
    }

    #[test]
    fn a_saved_font_scale_scales_the_runs() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr><a:normAutofit fontScale="80000" lnSpcReduction="20000"/></a:bodyPr>
                 <a:lstStyle/><a:p><a:r><a:rPr sz="2000"/><a:t>Scaled</a:t></a:r></a:p></p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a run");
        };
        // 20 pt at 80 %.
        assert_eq!(run.style.size, Twips::from_pt(16.0));
        // Default spacing is one single line, reduced by 20 %.
        assert!(
            matches!(paragraph.style.line_spacing, LineSpacing::MultipleEm(factor) if (factor - 0.8).abs() < 1e-9),
            "{:?}",
            paragraph.style.line_spacing
        );
    }

    #[test]
    fn vertical_text_and_justify_anchor_are_reported() {
        let (body, mut ctx) = parse(
            r#"<p:txBody><a:bodyPr vert="vert" anchor="just"/><a:lstStyle/><a:p/></p:txBody>"#,
        );
        assert_eq!(body.writing_mode, ofdbox_folio_ir::WritingMode::Vert90);
        assert_eq!(body.anchor, VerticalAlign::Top);
        assert_eq!(ctx.approximated_anchors, 1);
        ctx.finish();
        assert!(!ctx.diagnostics.is_empty());
    }

    #[test]
    fn runs_carry_size_colour_and_style() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:pPr algn="ctr"/>
                 <a:r><a:rPr sz="2400" b="1" i="1" u="sng"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill>
                   <a:latin typeface="Arial"/></a:rPr><a:t>Hello</a:t></a:r></a:p></p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(paragraph.style.align, Align::Center);
        match &paragraph.runs[0] {
            Inline::Text(run) => {
                assert_eq!(run.text, "Hello");
                assert_eq!(run.style.size, Twips::from_pt(24.0));
                assert!(run.style.bold && run.style.italic && run.style.underline);
                assert_eq!(
                    run.style.color,
                    ofdbox_folio_ir::Rgba::from_rgb(0xFF, 0x00, 0x00)
                );
                assert_eq!(run.style.family.name, "Arial");
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn paragraph_indents_spacing_and_line_height_are_read() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/><a:p>
                 <a:pPr marL="342900" indent="-342900">
                   <a:lnSpc><a:spcPct val="150000"/></a:lnSpc>
                   <a:spcBef><a:spcPts val="1200"/></a:spcBef>
                 </a:pPr>
                 <a:r><a:t>item</a:t></a:r></a:p></p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        // 0.375 in on both, the indent hanging by the same amount.
        assert_eq!(paragraph.style.left_indent, Twips::from_mm(9.525));
        assert_eq!(paragraph.style.first_line_indent, Twips::from_mm(-9.525));
        // 150 % of a single line.
        assert!(
            matches!(paragraph.style.line_spacing, LineSpacing::MultipleEm(factor) if (factor - 1.5).abs() < 1e-9),
            "{:?}",
            paragraph.style.line_spacing
        );
        assert_eq!(paragraph.style.space_before, Twips::from_pt(12.0));
    }

    #[test]
    fn a_bullet_char_becomes_marker_text_and_a_tab_stop() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr marL="342900" indent="-342900"><a:buChar char="•"/></a:pPr>
                   <a:r><a:t>one</a:t></a:r></a:p>
                 <a:p><a:pPr marL="342900" indent="-342900"><a:buChar char="•"/></a:pPr>
                   <a:r><a:t>two</a:t></a:r></a:p></p:txBody>"#,
        );
        assert_eq!(
            paragraph_text(&body, 0),
            format!("•{}one", super::MARKER_TAB)
        );
        assert_eq!(
            paragraph_text(&body, 1),
            format!("•{}two", super::MARKER_TAB)
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(paragraph.style.tabs.len(), 1);
        assert_eq!(
            paragraph.style.tabs[0].position,
            paragraph.style.left_indent
        );
    }

    #[test]
    fn a_run_shadow_lands_on_the_text_body() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr sz="2000"><a:effectLst>
                     <a:outerShdw blurRad="12700" dist="25400" dir="0"><a:srgbClr val="FF0000"/></a:outerShdw>
                   </a:effectLst></a:rPr><a:t>one</a:t></a:r></a:p>
               </p:txBody>"#,
        );
        let shadow = body.text_shadow.expect("shadow");
        assert_eq!(shadow.color, Rgba::from_rgb(255, 0, 0));
        // 12700 EMU is 1 pt of blur, 25400 EMU is 2 pt of offset to the right.
        assert!((shadow.blur - 0.352778).abs() < 1e-4);
        assert!((shadow.offset.0 - 0.705556).abs() < 1e-4);
        assert!(shadow.offset.1.abs() < 1e-9);
    }

    #[test]
    fn a_body_without_a_shadow_run_has_no_text_shadow() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr lang="en-US"/><a:t>one</a:t></a:r></a:p>
               </p:txBody>"#,
        );
        assert!(body.text_shadow.is_none());
    }

    #[test]
    fn a_shape_list_style_refines_the_role_style() {
        let role = template(
            r#"<p:txStyles><p:bodyStyle><a:lvl1pPr marL="457200" indent="-457200" algn="ctr">
                 <a:defRPr sz="3200"><a:solidFill><a:srgbClr val="112233"/></a:solidFill></a:defRPr>
               </a:lvl1pPr></p:bodyStyle></p:txStyles>"#,
        );
        let (body, _) = parse_with_template(
            r#"<p:txBody><a:bodyPr/><a:lstStyle><a:lvl1pPr algn="r"><a:defRPr b="1"/></a:lvl1pPr></a:lstStyle>
                 <a:p><a:r><a:t>one</a:t></a:r></a:p>
               </p:txBody>"#,
            &role,
        );
        let block = &body.blocks[0];
        let paragraph = match block {
            Block::Paragraph(paragraph) => paragraph,
            other => panic!("expected a paragraph, got {other:?}"),
        };
        // Declared only by the role's level.
        assert_eq!(paragraph.style.left_indent, Twips::from_mm(12.7));
        assert_eq!(paragraph.style.first_line_indent, Twips::from_mm(-12.7));
        // Overridden by the shape's list style.
        assert_eq!(paragraph.style.align, Align::Right);
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a text run");
        };
        assert_eq!(run.style.size, Twips::from_pt(32.0));
        assert!(run.style.bold);
        assert_eq!(run.style.color, Rgba::from_rgb(0x11, 0x22, 0x33));
    }

    #[test]
    fn a_deeper_level_falls_back_to_a_shallower_one() {
        let role = template(
            r#"<p:txStyles><p:bodyStyle><a:lvl1pPr marL="457200" indent="-457200" algn="l">
                 <a:defRPr sz="2000"/></a:lvl1pPr></p:bodyStyle></p:txStyles>"#,
        );
        let (body, _) = parse_with_template(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr lvl="2"/><a:r><a:t>deep</a:t></a:r></a:p>
               </p:txBody>"#,
            &role,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(paragraph.style.left_indent, Twips::from_mm(12.7));
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a text run");
        };
        assert_eq!(run.style.size, Twips::from_pt(20.0));
    }

    #[test]
    fn a_negative_letter_spacing_is_read_from_the_run() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr sz="2000" spc="-100"/><a:t>one</a:t></a:r></a:p>
               </p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(run) = &paragraph.runs[0] else {
            panic!("expected a text run");
        };
        // `spc` is in hundredths of a point: -100 condenses by one point.
        assert_eq!(run.style.letter_spacing, Twips::from_pt(-1.0));
    }

    #[test]
    fn a_bullet_keeps_its_own_font_colour_and_size() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr marL="342900" indent="-342900">
                     <a:buClr><a:srgbClr val="FF0000"/></a:buClr>
                     <a:buSzPct val="50000"/>
                     <a:buFont typeface="Wingdings 2"/>
                     <a:buChar char="&#xF0A7;"/>
                   </a:pPr>
                   <a:r><a:rPr sz="2000"/><a:t>one</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        let Inline::Text(marker) = &paragraph.runs[0] else {
            panic!("expected the marker run");
        };
        // The marker is its own run: symbol font, its colour, half the text size.
        assert_eq!(marker.style.family.name, "Wingdings 2");
        assert!(marker.style.family.fallback.is_empty());
        assert_eq!(marker.style.color, Rgba::from_rgb(255, 0, 0));
        assert_eq!(marker.style.size, Twips::from_pt(10.0));
        // The text that follows keeps the paragraph's own run style.
        let Inline::Text(text) = &paragraph.runs[1] else {
            panic!("expected the text run");
        };
        assert_ne!(text.style.family.name, "Wingdings 2");
        assert_eq!(text.style.size, Twips::from_pt(20.0));
    }

    #[test]
    fn automatic_numbers_advance_per_level() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr marL="342900" indent="-342900"><a:buAutoNum type="arabicPeriod"/></a:pPr><a:r><a:t>a</a:t></a:r></a:p>
                 <a:p><a:pPr marL="342900" indent="-342900"><a:buAutoNum type="arabicPeriod"/></a:pPr><a:r><a:t>b</a:t></a:r></a:p>
                 <a:p><a:pPr lvl="1" marL="685800" indent="-342900"><a:buAutoNum type="alphaLcPeriod"/></a:pPr><a:r><a:t>c</a:t></a:r></a:p>
                 <a:p><a:pPr marL="342900" indent="-342900"><a:buAutoNum type="arabicPeriod"/></a:pPr><a:r><a:t>d</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        assert_eq!(
            paragraph_text(&body, 0),
            format!("1.{}a", super::MARKER_TAB)
        );
        assert_eq!(
            paragraph_text(&body, 1),
            format!("2.{}b", super::MARKER_TAB)
        );
        assert_eq!(
            paragraph_text(&body, 2),
            format!("a.{}c", super::MARKER_TAB)
        );
        // Returning to level 0 continues its sequence, so the nested level does
        // not reset it.
        assert_eq!(
            paragraph_text(&body, 3),
            format!("3.{}d", super::MARKER_TAB)
        );
    }

    #[test]
    fn a_marker_never_starts_left_of_the_box() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr indent="-457200"><a:buChar char="•"/></a:pPr><a:r><a:t>x</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        let Block::Paragraph(paragraph) = &body.blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(paragraph.style.left_indent, Twips::ZERO);
        assert_eq!(paragraph.style.first_line_indent, Twips::ZERO);
    }

    #[test]
    fn a_soft_break_becomes_a_newline_in_the_run() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:t>first</a:t></a:r><a:br/><a:r><a:t>second</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        assert_eq!(paragraph_text(&body, 0), "first\nsecond");
    }

    #[test]
    fn a_field_is_drawn_from_its_cached_text() {
        let (body, ctx) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:fld id="{41E31339-41C5-49AA-89A7-C60FA99BE754}" type="slidenum">
                   <a:rPr lang="en-US" sz="1200"/><a:t>12</a:t></a:fld></a:p>
                 </p:txBody>"#,
        );
        assert_eq!(paragraph_text(&body, 0), "12");
        assert_eq!(ctx.cached_fields, 1);
    }

    #[test]
    fn an_empty_bulleted_paragraph_draws_no_marker() {
        let (body, _) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:pPr><a:buClr><a:srgbClr val="CC0000"/></a:buClr><a:buFont typeface="Wingdings 2"/><a:buChar char="ê"/></a:pPr><a:endParaRPr lang="en-US" sz="1800"/></a:p>
                 </p:txBody>"#,
        );
        assert_eq!(paragraph_text(&body, 0), "");
    }

    #[test]
    fn a_run_without_a_size_is_counted() {
        let (_, mut ctx) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>x</a:t></a:r></a:p></p:txBody>"#,
        );
        assert_eq!(ctx.default_text_size_runs, 1);
        ctx.finish();
        assert!(
            ctx.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("18 pt"))
        );
    }

    #[test]
    fn an_autofit_scale_snaps_font_sizes_to_whole_points() {
        assert_eq!(
            super::scale_font_size(Twips::from_pt(44.0), 0.9),
            Twips::from_pt(40.0)
        );
        assert_eq!(
            super::scale_font_size(Twips::from_pt(32.0), 0.925),
            Twips::from_pt(30.0)
        );
        assert_eq!(
            super::scale_font_size(Twips::from_pt(32.0), 0.625),
            Twips::from_pt(20.0)
        );
    }

    #[test]
    fn theme_fonts_are_counted() {
        let (_, mut ctx) = parse(
            r#"<p:txBody><a:bodyPr/><a:lstStyle/>
                 <a:p><a:r><a:rPr><a:latin typeface="+mn-lt"/></a:rPr><a:t>x</a:t></a:r></a:p>
                 </p:txBody>"#,
        );
        assert_eq!(ctx.theme_font_runs, 1);
        ctx.finish();
        assert!(!ctx.diagnostics.is_empty());
    }

    #[test]
    fn absolute_paragraph_spacing_clears_inherited_line_spacing() {
        let mut style = ofdbox_folio_ir::ParaStyle {
            space_before_lines: Some(0.0),
            space_after_lines: Some(0.0),
            ..Default::default()
        };
        let overlay = super::ParaOverlay {
            space_before: Some(Twips::from_pt(6.0)),
            space_after: Some(Twips::from_pt(6.0)),
            ..Default::default()
        };
        overlay.apply(&mut style);
        assert_eq!(style.space_before, Twips::from_pt(6.0));
        assert_eq!(style.space_after, Twips::from_pt(6.0));
        assert_eq!(style.space_before_lines, None);
        assert_eq!(style.space_after_lines, None);
    }

    #[test]
    fn numbering_schemes_format() {
        let mut ctx = ParseCtx::default();
        assert_eq!(auto_number("arabicPeriod", 3, &mut ctx), "3.");
        assert_eq!(auto_number("alphaLcPeriod", 2, &mut ctx), "b.");
        assert_eq!(auto_number("alphaUcParenBoth", 27, &mut ctx), "(AA)");
        assert_eq!(auto_number("romanUcPeriod", 4, &mut ctx), "IV.");
        assert_eq!(auto_number("romanLcPeriod", 9, &mut ctx), "ix.");
        assert_eq!(auto_number("circleNumDbPlain", 1, &mut ctx), "1.");
        assert!(ctx.unsupported_bullets.contains("circleNumDbPlain"));
    }
}
