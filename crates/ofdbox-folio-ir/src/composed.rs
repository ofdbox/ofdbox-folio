//! Composed-layout document model (Composed IR).
//!
//! The IR ladder is Flow -> Composed -> Fixed:
//!
//! - [`crate::flow`] is reflowable: content and order, no position.
//! - Composed is positioned: every page has its final size, and every item its
//!   final place in z-order, but the text inside a [`FlowBox`] is still a flow
//!   that has not been turned into glyphs.
//! - [`crate::fixed`] is typeset: glyph ids, glyph positions and paths, ready to
//!   cache and render.
//!
//! Composed is the model for page-oriented documents whose pages carry live
//! text: presentations (PPTX, ODP, UOF-P, WPS DPS), and pre-printed forms with
//! variable text regions. Page composition (`Flow -> Composed`) decides where
//! content goes and may add pages; typesetting (`Composed -> Fixed`) never
//! changes the page count, so a page that does not fit shrinks or overflows its
//! own box instead of turning into two pages.
//!
//! # Units
//!
//! Geometry ([`ComposedPage::size`], [`FlowBox::extent`], [`Insets`], image
//! rectangles, transforms) is millimetres, like Fixed IR. The content of a
//! [`FlowBox`] is [`crate::flow::Block`], which is in twips. This is the only
//! place in the library where the two units meet; typesetting converts once.
//!
//! Adapters convert their format's native unit before building this model and
//! never hand it a format unit: DrawingML EMU is `mm = emu / 36000` exactly
//! (1 inch = 914400 EMU, 1 mm = 36000 EMU), ODF length suffixes and PDF points
//! convert the same way.

use std::sync::Arc;

use crate::asset::{AssetId, ResourceStore};
use crate::fixed::{Clip, OutlineItem};
use crate::flow::{Block, LinkTarget, StyleSheet, Table, VerticalAlign};
use crate::geometry::{Matrix, Point, Rect, Size};
use crate::meta::{Metadata, Report};
use crate::paint::{FillRule, Paint, Shadow, StrokePaint};
use crate::path::Path;

/// A document whose pages are already composed.
///
/// Pages are independent: nothing flows from one page to the next, and a page's
/// content is not affected by its neighbours. Shared content (a master
/// background, a theme) is resolved into each page by the adapter, so the model
/// itself carries no inheritance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ComposedDocument {
    /// Document metadata.
    pub metadata: Metadata,
    /// Named styles used by the text inside [`FlowBox`]es.
    pub styles: StyleSheet,
    /// Pages, in presentation order.
    pub pages: Vec<ComposedPage>,
    /// Outline resolved to page numbers and coordinates (for a deck: slide
    /// titles).
    pub outline: Vec<OutlineItem>,
    /// Document-level fonts and images.
    pub resources: ResourceStore,
    /// Import and degradation diagnostics.
    pub report: Report,
}

impl ComposedDocument {
    /// Create an empty document.
    pub fn new(metadata: Metadata) -> Self {
        Self {
            metadata,
            ..Self::default()
        }
    }

    /// Append a page.
    pub fn push_page(&mut self, page: ComposedPage) {
        self.pages.push(page);
    }

    /// Validate every page.
    pub fn validate(&self) -> Result<(), ComposedError> {
        for page in &self.pages {
            page.validate()?;
        }
        Ok(())
    }
}

/// One composed page.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedPage {
    /// Page size in millimetres.
    pub size: Size,
    /// Page background paint; complex backgrounds are ordinary items instead.
    pub background: Option<Paint>,
    /// Page content in z-order: earlier items are painted first.
    pub items: Vec<ComposedItem>,
    /// Page label, such as a slide number; `None` means the physical index.
    pub label: Option<String>,
}

impl ComposedPage {
    /// Create an empty page of the given size.
    pub fn new(size: Size) -> Self {
        Self {
            size,
            background: None,
            items: Vec::new(),
            label: None,
        }
    }

    /// Validate the page size and the geometry of every item.
    pub fn validate(&self) -> Result<(), ComposedError> {
        if !self.size.is_valid() || self.size.is_empty() {
            return Err(ComposedError::InvalidPageSize);
        }
        for item in &self.items {
            validate_item(item)?;
        }
        Ok(())
    }
}

/// One element of a composed page.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ComposedItem {
    /// A transformed group of items.
    Group(ComposedGroup),
    /// A drawn shape, optionally carrying text.
    Shape(Box<ComposedShape>),
    /// A picture.
    Image(ComposedImage),
    /// A text region whose content still flows.
    Flow(FlowBox),
    /// A fixed-grid table.
    Table(ComposedTable),
}

impl ComposedItem {
    /// The transform from this item's local space to its parent space.
    pub fn transform(&self) -> Matrix {
        match self {
            Self::Group(group) => group.transform,
            Self::Shape(shape) => shape.transform,
            Self::Image(image) => image.transform,
            Self::Flow(flow) => flow.transform,
            Self::Table(table) => table.transform,
        }
    }
}

/// A transformed group of items.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedGroup {
    /// Transform from the group local space to the parent space.
    pub transform: Matrix,
    /// Optional clipping region, in group local space.
    pub clip: Option<Arc<Clip>>,
    /// Group opacity, ranging from 0.0 to 1.0.
    pub opacity: f32,
    /// Child items in z-order.
    pub children: Vec<ComposedItem>,
}

impl Default for ComposedGroup {
    fn default() -> Self {
        Self {
            transform: Matrix::IDENTITY,
            clip: None,
            opacity: 1.0,
            children: Vec::new(),
        }
    }
}

/// A drawn shape.
///
/// The shape may carry text: [`ComposedShape::text`] is laid out inside the
/// shape's local space, so it rotates and moves with the shape, like
/// PresentationML's `p:sp` with a `p:txBody`.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedShape {
    /// Outline in local space.
    pub geometry: Geometry,
    /// Transform from the shape local space to the parent space.
    pub transform: Matrix,
    /// Fill paint.
    pub fill: Option<Paint>,
    /// Stroke.
    pub stroke: Option<StrokePaint>,
    /// Fill rule.
    pub rule: FillRule,
    /// Text laid out inside the shape, in the shape's local space.
    pub text: Option<FlowBox>,
    /// Hyperlink covering the shape.
    pub link: Option<LinkTarget>,
    /// Outer shadow cast by the shape's geometry.
    pub shadow: Option<Shadow>,
    /// Outer shadow cast by the shape's text.
    ///
    /// PowerPoint lets a shadow sit on the runs of a text body; the composed IR
    /// keeps one shadow per body because a flow box has no per-run effect slot.
    pub text_shadow: Option<Shadow>,
    /// Reflection below the shape's text.
    pub text_reflection: Option<TextReflection>,
}

/// A text reflection approximated as mirrored fade bands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextReflection {
    /// Opacity of the nearest reflected band, in `0..=1`.
    pub opacity: f64,
    /// Gap between the text's bottom and the reflected copy, in millimetres.
    pub distance: f64,
}

impl ComposedShape {
    /// Create an unfilled shape.
    pub fn new(geometry: Geometry) -> Self {
        Self {
            geometry,
            transform: Matrix::IDENTITY,
            fill: None,
            stroke: None,
            rule: FillRule::default(),
            text: None,
            link: None,
            shadow: None,
            text_shadow: None,
            text_reflection: None,
        }
    }

    /// Set the fill paint.
    pub fn with_fill(mut self, fill: Paint) -> Self {
        self.fill = Some(fill);
        self
    }

    /// Set the transform.
    pub fn with_transform(mut self, transform: Matrix) -> Self {
        self.transform = transform;
        self
    }
}

/// A picture.
///
/// [`ComposedImage::rect`] is the box the image content is drawn into, in the
/// item's local space; an empty rectangle means "the image's own pixel size".
/// The transform then maps that local space into the parent's. A source crop
/// (`a:srcRect`) is expressed by drawing the image larger than the visible box
/// and clipping it, because the renderer has no source rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedImage {
    /// Image resource.
    pub asset: AssetId,
    /// Destination box in local space; empty means the image's pixel size.
    pub rect: Rect,
    /// Transform from image local space to the parent space.
    pub transform: Matrix,
    /// Image opacity, ranging from 0.0 to 1.0.
    pub alpha: f32,
    /// Hyperlink covering the picture.
    pub link: Option<LinkTarget>,
    /// Outer shadow cast by the picture.
    pub shadow: Option<Shadow>,
}

impl ComposedImage {
    /// Create a picture placed with the identity transform.
    pub fn new(asset: AssetId) -> Self {
        Self {
            asset,
            rect: Rect::default(),
            transform: Matrix::IDENTITY,
            alpha: 1.0,
            link: None,
            shadow: None,
        }
    }
}

/// A fixed-grid table.
///
/// The table reuses [`Table`] from Flow IR for its cells, widths and borders,
/// but a composed table never breaks across pages: row heights are minimums and
/// a table that overflows its frame is a diagnostic, not a new page.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedTable {
    /// Table content and formatting.
    pub table: Table,
    /// Transform from table local space to the parent space.
    pub transform: Matrix,
}

impl ComposedTable {
    /// Create a table with the identity transform.
    pub fn new(table: Table) -> Self {
        Self {
            table,
            transform: Matrix::IDENTITY,
        }
    }
}

/// A region whose text still flows.
///
/// How a WordArt shape fits and warps its text inside its box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WordArt {
    /// The text is stretched to fill the box without distortion (`textPlain`).
    Plain,
    /// The text fills the box and slants upward to the right (`textSlantUp`).
    SlantUp,
    /// The text fills the box height and leans right (`textFadeUp`).
    FadeUp,
}

/// This is the unit a slide is made of: a fixed box (`extent`, placed by
/// `transform`) whose content is ordinary Flow IR blocks. The box never
/// paginates; when the content does not fit, [`Autofit`] decides whether the box
/// grows, the text shrinks, or the text overflows and is reported.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowBox {
    /// Box size in millimetres, in the box's local space.
    pub extent: Size,
    /// Transform from the box local space to the parent space.
    pub transform: Matrix,
    /// Distance the text keeps from the box edges.
    pub insets: Insets,
    /// Vertical placement of the text block inside the box.
    pub anchor: VerticalAlign,
    /// Line wrapping inside the box.
    pub wrap: BoxWrap,
    /// What to do when the text does not fit.
    pub autofit: Autofit,
    /// Writing direction.
    pub writing_mode: WritingMode,
    /// Number of text columns; 1 means a single column.
    pub columns: u16,
    /// Flowing content.
    pub blocks: Vec<Block>,
    /// Hyperlink covering the box.
    pub link: Option<LinkTarget>,
    /// WordArt fitting and warp; `None` for an ordinary text box.
    pub wordart: Option<WordArt>,
}

impl FlowBox {
    /// Create a box with the given size and content.
    pub fn new(extent: Size, blocks: Vec<Block>) -> Self {
        Self {
            extent,
            transform: Matrix::IDENTITY,
            insets: Insets::default(),
            anchor: VerticalAlign::Top,
            wrap: BoxWrap::Wrap,
            autofit: Autofit::None,
            writing_mode: WritingMode::Horizontal,
            columns: 1,
            blocks,
            link: None,
            wordart: None,
        }
    }

    /// The width available to the text after the insets.
    pub fn text_width(&self) -> f64 {
        (self.extent.width - self.insets.left - self.insets.right).max(0.0)
    }

    /// The height available to the text after the insets.
    pub fn text_height(&self) -> f64 {
        (self.extent.height - self.insets.top - self.insets.bottom).max(0.0)
    }

    /// Set the transform.
    pub fn with_transform(mut self, transform: Matrix) -> Self {
        self.transform = transform;
        self
    }
}

/// The distance a text block keeps from the edges of its box, in millimetres.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    /// Distance from the left edge.
    pub left: f64,
    /// Distance from the top edge.
    pub top: f64,
    /// Distance from the right edge.
    pub right: f64,
    /// Distance from the bottom edge.
    pub bottom: f64,
}

impl Insets {
    /// Use the same inset on all four sides.
    pub const fn uniform(value: f64) -> Self {
        Self {
            left: value,
            top: value,
            right: value,
            bottom: value,
        }
    }

    /// Whether every inset is finite.
    pub fn is_finite(&self) -> bool {
        self.left.is_finite()
            && self.top.is_finite()
            && self.right.is_finite()
            && self.bottom.is_finite()
    }
}

/// Line wrapping inside a [`FlowBox`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BoxWrap {
    /// Break lines at the box width.
    #[default]
    Wrap,
    /// Only break where the content says so; lines may overflow the box.
    NoWrap,
}

/// What happens when the text does not fit its box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Autofit {
    /// Keep the text at its size; it overflows the box and is reported.
    #[default]
    None,
    /// Shrink the text until it fits.
    Shrink,
    /// Grow the box until the text fits.
    Grow,
}

/// Writing direction of a [`FlowBox`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WritingMode {
    /// Left to right, top to bottom.
    #[default]
    Horizontal,
    /// Rotated 90 degrees clockwise, reading bottom to top.
    Vert90,
    /// Rotated 270 degrees clockwise, reading top to bottom.
    Vert270,
    /// East Asian vertical layout, with upright Latin text.
    EastAsianVertical,
}

/// The outline of a shape, in the shape's local space.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Geometry {
    /// An arbitrary path.
    Path(Arc<Path>),
    /// An axis-aligned rectangle.
    Rect(Rect),
    /// A rectangle with rounded corners.
    RoundRect {
        /// The rectangle the corners are cut from.
        rect: Rect,
        /// Corner radius in millimetres, clamped to half the shorter side.
        radius: f64,
    },
    /// An ellipse inscribed in the rectangle.
    Ellipse(Rect),
}

impl Geometry {
    /// Resolve the outline into a path in the shape's local space.
    pub fn to_path(&self) -> Path {
        match self {
            Self::Path(path) => Path::from_segments(path.segments().to_vec()),
            Self::Rect(rect) => rect.to_path(),
            Self::RoundRect { rect, radius } => round_rect_path(*rect, *radius),
            Self::Ellipse(rect) => ellipse_path(*rect),
        }
    }

    /// Bounding box in the shape's local space.
    pub fn bounds(&self) -> Option<Rect> {
        match self {
            Self::Path(path) => path.bounds(),
            Self::Rect(rect) | Self::Ellipse(rect) | Self::RoundRect { rect, .. } => Some(*rect),
        }
    }

    /// The shape's own size.
    pub fn extent(&self) -> Option<Size> {
        self.bounds().map(|rect| Size::new(rect.width, rect.height))
    }
}

fn round_rect_path(rect: Rect, radius: f64) -> Path {
    let radius = if radius.is_finite() {
        radius
            .max(0.0)
            .min(rect.width.abs().min(rect.height.abs()) / 2.0)
    } else {
        0.0
    };
    if radius <= 0.0 {
        return rect.to_path();
    }
    let (x, y) = (rect.x, rect.y);
    let (right, bottom) = (rect.right(), rect.bottom());
    let mut path = Path::new();
    path.move_to(Point::new(x + radius, y));
    path.line_to(Point::new(right - radius, y));
    path.arc_to(
        radius,
        radius,
        0.0,
        false,
        true,
        Point::new(right, y + radius),
    );
    path.line_to(Point::new(right, bottom - radius));
    path.arc_to(
        radius,
        radius,
        0.0,
        false,
        true,
        Point::new(right - radius, bottom),
    );
    path.line_to(Point::new(x + radius, bottom));
    path.arc_to(
        radius,
        radius,
        0.0,
        false,
        true,
        Point::new(x, bottom - radius),
    );
    path.line_to(Point::new(x, y + radius));
    path.arc_to(radius, radius, 0.0, false, true, Point::new(x + radius, y));
    path.close();
    path
}

fn ellipse_path(rect: Rect) -> Path {
    let center = rect.center();
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;
    let mut path = Path::new();
    path.move_to(Point::new(center.x - rx, center.y));
    path.arc_to(
        rx,
        ry,
        0.0,
        false,
        true,
        Point::new(center.x + rx, center.y),
    );
    path.arc_to(
        rx,
        ry,
        0.0,
        false,
        true,
        Point::new(center.x - rx, center.y),
    );
    path.close();
    path
}

fn validate_item(item: &ComposedItem) -> Result<(), ComposedError> {
    match item {
        ComposedItem::Group(group) => {
            if !group.transform.is_finite() {
                return Err(ComposedError::NonFiniteGeometry);
            }
            if !group.opacity.is_finite() || !(0.0..=1.0).contains(&group.opacity) {
                return Err(ComposedError::InvalidOpacity);
            }
            for child in &group.children {
                validate_item(child)?;
            }
            Ok(())
        }
        ComposedItem::Shape(shape) => {
            if !shape.transform.is_finite() {
                return Err(ComposedError::NonFiniteGeometry);
            }
            if let Some(bounds) = shape.geometry.bounds()
                && !bounds.is_finite()
            {
                return Err(ComposedError::NonFiniteGeometry);
            }
            if let Some(text) = &shape.text {
                validate_flow_box(text)?;
            }
            Ok(())
        }
        ComposedItem::Image(image) => {
            if !image.transform.is_finite() || !image.rect.is_finite() {
                return Err(ComposedError::NonFiniteGeometry);
            }
            if !image.alpha.is_finite() || !(0.0..=1.0).contains(&image.alpha) {
                return Err(ComposedError::InvalidOpacity);
            }
            Ok(())
        }
        ComposedItem::Flow(flow) => validate_flow_box(flow),
        ComposedItem::Table(table) => {
            if !table.transform.is_finite() {
                return Err(ComposedError::NonFiniteGeometry);
            }
            Ok(())
        }
    }
}

fn validate_flow_box(flow: &FlowBox) -> Result<(), ComposedError> {
    if !flow.extent.is_valid() || !flow.transform.is_finite() || !flow.insets.is_finite() {
        return Err(ComposedError::NonFiniteGeometry);
    }
    if flow.extent.is_empty() {
        return Err(ComposedError::InvalidFlowBox);
    }
    if flow.insets.left + flow.insets.right >= flow.extent.width
        || flow.insets.top + flow.insets.bottom >= flow.extent.height
    {
        return Err(ComposedError::InvalidFlowBox);
    }
    Ok(())
}

/// A composed document validation error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ComposedError {
    /// A page has a zero, negative, or non-finite size.
    #[error("invalid composed page size")]
    InvalidPageSize,
    /// A geometry value is not finite.
    #[error("composed geometry contains non-finite values")]
    NonFiniteGeometry,
    /// An opacity is outside `0.0..=1.0` or not finite.
    #[error("composed opacity is outside 0.0..=1.0")]
    InvalidOpacity,
    /// A flow box has a zero extent or insets that leave no text area.
    #[error("invalid flow box")]
    InvalidFlowBox,
}

#[cfg(test)]
mod tests {
    use super::{
        Autofit, BoxWrap, ComposedDocument, ComposedError, ComposedGroup, ComposedItem,
        ComposedPage, FlowBox, Geometry, Insets, WritingMode,
    };
    use crate::flow::VerticalAlign;
    use crate::geometry::{Matrix, Rect, Size};
    use crate::meta::Metadata;
    use crate::path::PathSegment;

    #[test]
    fn rect_geometry_is_four_sides() {
        let path = Geometry::Rect(Rect::new(0.0, 0.0, 10.0, 5.0)).to_path();
        assert_eq!(path.segments().len(), 5);
        assert_eq!(path.bounds(), Some(Rect::new(0.0, 0.0, 10.0, 5.0)));
    }

    #[test]
    fn round_rect_uses_arcs_and_clamps_radius() {
        let path = Geometry::RoundRect {
            rect: Rect::new(0.0, 0.0, 10.0, 4.0),
            radius: 100.0,
        }
        .to_path();
        let arcs = path
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::ArcTo { .. }))
            .count();
        assert_eq!(arcs, 4);
        assert_eq!(path.bounds(), Some(Rect::new(0.0, 0.0, 10.0, 4.0)));
    }

    #[test]
    fn ellipse_is_two_half_arcs() {
        let path = Geometry::Ellipse(Rect::new(0.0, 0.0, 20.0, 10.0)).to_path();
        let arcs = path
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::ArcTo { .. }))
            .count();
        assert_eq!(arcs, 2);
    }

    #[test]
    fn geometry_extent_reports_the_bounding_box() {
        let extent = Geometry::Rect(Rect::new(3.0, 4.0, 20.0, 10.0)).extent();
        assert_eq!(extent, Some(Size::new(20.0, 10.0)));
    }

    #[test]
    fn flow_box_defaults_are_top_anchored_and_wrapping() {
        let flow = FlowBox::new(Size::new(100.0, 50.0), Vec::new());
        assert_eq!(flow.anchor, VerticalAlign::Top);
        assert_eq!(flow.wrap, BoxWrap::Wrap);
        assert_eq!(flow.autofit, Autofit::None);
        assert_eq!(flow.writing_mode, WritingMode::Horizontal);
        assert_eq!(flow.transform, Matrix::IDENTITY);
        assert_eq!(flow.text_width(), 100.0);
    }

    #[test]
    fn flow_box_text_area_excludes_insets() {
        let mut flow = FlowBox::new(Size::new(100.0, 50.0), Vec::new());
        flow.insets = Insets::uniform(5.0);
        assert_eq!(flow.text_width(), 90.0);
        assert_eq!(flow.text_height(), 40.0);
    }

    #[test]
    fn empty_page_and_document_validate() {
        let mut document = ComposedDocument::new(Metadata::default());
        document.push_page(ComposedPage::new(Size::new(338.667, 190.5)));
        assert!(document.validate().is_ok());
        assert_eq!(document.pages.len(), 1);
    }

    #[test]
    fn zero_sized_page_is_rejected() {
        let page = ComposedPage::new(Size::new(0.0, 0.0));
        assert_eq!(page.validate(), Err(ComposedError::InvalidPageSize));
    }

    #[test]
    fn non_finite_transform_is_rejected() {
        let mut page = ComposedPage::new(Size::new(100.0, 100.0));
        page.items.push(ComposedItem::Group(ComposedGroup {
            transform: Matrix::translate(f64::NAN, 0.0),
            ..ComposedGroup::default()
        }));
        assert_eq!(page.validate(), Err(ComposedError::NonFiniteGeometry));
    }

    #[test]
    fn flow_box_with_no_text_area_is_rejected() {
        let mut flow = FlowBox::new(Size::new(10.0, 10.0), Vec::new());
        flow.insets = Insets::uniform(6.0);
        let mut page = ComposedPage::new(Size::new(100.0, 100.0));
        page.items.push(ComposedItem::Flow(flow));
        assert_eq!(page.validate(), Err(ComposedError::InvalidFlowBox));
    }

    #[test]
    fn opacity_outside_range_is_rejected() {
        let mut page = ComposedPage::new(Size::new(100.0, 100.0));
        page.items.push(ComposedItem::Group(ComposedGroup {
            opacity: 1.5,
            ..ComposedGroup::default()
        }));
        assert_eq!(page.validate(), Err(ComposedError::InvalidOpacity));
    }
}
