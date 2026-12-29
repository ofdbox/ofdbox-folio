//! Composed layout: Composed IR -> Fixed IR.
//!
//! [`layout_composed`] turns a [`ofdbox_folio_ir::ComposedDocument`] into a
//! [`ofdbox_folio_ir::FixedDocument`]. The step is page-count preserving: every
//! composed page becomes exactly one fixed page, and content that does not fit
//! its box is reported instead of spilled onto a new page.
//!
//! # How a flow box is laid out
//!
//! A [`ofdbox_folio_ir::FlowBox`] holds ordinary Flow IR blocks, so the box is
//! typeset by building a one-section [`ofdbox_folio_ir::FlowDocument`] whose page
//! is the box (page size = box extent, margins = insets) and running the page
//! engine on it. That reuses paragraph, table, tab stop, bullet and line-breaking
//! behaviour unchanged, and it keeps this module from growing a second text
//! engine. The cost is that each box pays for its own font resolution: the page
//! engine builds a font store per call and has no cross-call cache yet.
//!
//! # Approximations
//!
//! Recorded as diagnostics in the output report, never silently:
//!
//! - vertical writing modes are laid out horizontally;
//! - `autofit = Grow` does not resize a shape, only the box used for anchoring;
//! - a table is typeset as one flow block in a box the size of its grid, so a
//!   table taller than its declared rows reports an overflow.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Autofit, Block, BoxWrap, Clip, ColumnWidth, ComposedDocument, ComposedGroup, ComposedImage,
    ComposedItem, ComposedPage, ComposedShape, ComposedTable, Diagnostic, DiagnosticCode, Element,
    FillRule, FixedDocument, FlowBox, FlowDocument, FontAsset, FontProvider, Group, ImageAsset,
    ImageElement, Inline, Insets, LineSpacing, LinkArea, LinkTarget, Margins, Matrix, Page,
    PageInfo, PageSetup, ParaStyle, Paragraph, PathElement, Point, Rect, Report, ResourceStore,
    Rotation, Scene, Shadow, Size, StyleSheet, Table, TextItem, TextLayer, TextLine, TextStyle,
    Twips, VerticalAlign, WordArt, WritingMode,
};

use crate::{LayoutError, LayoutOptions};

/// Typeset a composed document into a fixed document.
///
/// The page count is preserved: `pages.len()` is identical before and after, and
/// a box whose text does not fit is reported in [`FixedDocument::report`]
/// instead of adding a page.
pub fn layout_composed(
    document: &ComposedDocument,
    fonts: &mut dyn FontProvider,
) -> Result<FixedDocument, LayoutError> {
    layout_composed_with(document, fonts, LayoutOptions::default())
}

/// Typesetting entry point for composed documents with options.
pub fn layout_composed_with(
    document: &ComposedDocument,
    fonts: &mut dyn FontProvider,
    options: LayoutOptions,
) -> Result<FixedDocument, LayoutError> {
    document.validate()?;
    let mut fixed = FixedDocument {
        metadata: document.metadata.clone(),
        outline: document.outline.clone(),
        report: document.report.clone(),
        ..FixedDocument::default()
    };
    for (index, page) in document.pages.iter().enumerate() {
        let built = build_page(document, page, index, fonts, &options, &mut fixed)?;
        fixed.pages.push(built);
    }
    Ok(fixed)
}

fn build_page(
    document: &ComposedDocument,
    page: &ComposedPage,
    index: usize,
    fonts: &mut dyn FontProvider,
    options: &LayoutOptions,
    fixed: &mut FixedDocument,
) -> Result<Page, LayoutError> {
    let mut scene = Scene {
        size: page.size,
        ..Scene::default()
    };
    let mut text = TextAccumulator::default();
    let mut links: Vec<LinkArea> = Vec::new();
    if let Some(paint) = &page.background {
        scene.root.children.push(Element::Path(PathElement {
            path: Arc::new(Rect::new(0.0, 0.0, page.size.width, page.size.height).to_path()),
            transform: Matrix::IDENTITY,
            fill: Some(paint.clone()),
            stroke: None,
            rule: FillRule::NonZero,
        }));
    }
    {
        let mut builder = Builder {
            document,
            fonts,
            options,
            styles: &document.styles,
            resources: &mut fixed.resources,
            report: &mut fixed.report,
            elements: &mut scene.root.children,
            text: &mut text,
            links: &mut links,
            page_size: page.size,
        };
        for item in &page.items {
            builder.item(item, Matrix::IDENTITY, 0)?;
        }
    }
    let media_box = Rect::new(0.0, 0.0, page.size.width, page.size.height);
    Ok(Page {
        info: PageInfo {
            media_box,
            crop_box: media_box,
            rotation: Rotation::None,
            label: page.label.clone(),
        },
        content: scene,
        text: text.finish(index),
        templates: Vec::new(),
        links,
    })
}

/// Maximum nesting depth of composed groups.
const MAX_GROUP_DEPTH: u32 = 64;

/// Minimum scale [`Autofit::Shrink`] goes down to.
const MIN_SHRINK_SCALE: f64 = 0.55;

/// Room a growable text box gets so its content never paginates, in millimetres.
const GROW_HEADROOM_MM: f64 = 2000.0;

/// Wraps `children` in an untransformed group that casts `shadow`, so the renderer
/// draws one shadow from the silhouette of everything in it.
fn shadowed(children: Vec<Element>, shadow: Shadow) -> Element {
    Element::Group(Group {
        transform: Matrix::IDENTITY,
        clip: None,
        opacity: 1.0,
        children,
        shadow: Some(shadow),
        ..Group::default()
    })
}

/// Height assumed for a table row that declares none, in millimetres.
const DEFAULT_ROW_MM: f64 = 8.0;

/// Slack added to a table's height so its last border is not cut off.
const TABLE_SLACK_MM: f64 = 1.0;

/// The size a table needs, from its column widths and declared row heights.
fn table_extent(table: &Table) -> Size {
    let width: f64 = table
        .columns
        .iter()
        .map(|column| match column.width {
            ColumnWidth::Twips(width) => width.to_mm(),
            _ => 0.0,
        })
        .sum();
    let height: f64 = table
        .rows
        .iter()
        .map(|row| row.height.map_or(DEFAULT_ROW_MM, |height| height.to_mm()))
        .sum();
    Size::new(
        width.max(DEFAULT_ROW_MM),
        height.max(DEFAULT_ROW_MM) + TABLE_SLACK_MM,
    )
}

struct Builder<'a, 'b> {
    document: &'a ComposedDocument,
    fonts: &'b mut dyn FontProvider,
    options: &'a LayoutOptions,
    styles: &'a StyleSheet,
    resources: &'a mut ResourceStore,
    report: &'a mut Report,
    elements: &'a mut Vec<Element>,
    text: &'a mut TextAccumulator,
    links: &'a mut Vec<LinkArea>,
    page_size: Size,
}

impl Builder<'_, '_> {
    fn warn(&mut self, code: DiagnosticCode, message: impl Into<String>) {
        self.report.push(Diagnostic::warning(code, message));
    }

    fn item(&mut self, item: &ComposedItem, parent: Matrix, depth: u32) -> Result<(), LayoutError> {
        if depth > MAX_GROUP_DEPTH {
            self.warn(
                DiagnosticCode::LimitExceeded,
                "composed group nesting is deeper than the limit; the subtree was skipped",
            );
            return Ok(());
        }
        match item {
            ComposedItem::Group(group) => self.group(group, parent, depth),
            ComposedItem::Shape(shape) => self.shape(shape, parent),
            ComposedItem::Image(image) => self.image(image, parent),
            ComposedItem::Flow(flow) => self.flow(flow, parent),
            ComposedItem::Table(table) => self.table(table, parent),
            _ => {
                self.warn(
                    DiagnosticCode::Unsupported,
                    "unknown composed item kind was skipped",
                );
                Ok(())
            }
        }
    }

    fn group(
        &mut self,
        group: &ComposedGroup,
        parent: Matrix,
        depth: u32,
    ) -> Result<(), LayoutError> {
        let transform = group.transform.then(parent);
        if group.clip.is_none() && group.opacity >= 1.0 {
            for child in &group.children {
                self.item(child, transform, depth + 1)?;
            }
            return Ok(());
        }
        // A clipped or translucent group must stay isolated: its children are
        // collected with the identity transform and the group element carries
        // both the transform and the clip.
        let outer = std::mem::take(self.elements);
        let (item_mark, line_mark) = self.text.marks();
        let mut failure = None;
        for child in &group.children {
            if let Err(error) = self.item(child, Matrix::IDENTITY, depth + 1) {
                failure = Some(error);
                break;
            }
        }
        let inner = std::mem::replace(self.elements, outer);
        if let Some(error) = failure {
            return Err(error);
        }
        // Text items are stored in page space, so the group transform that the
        // scene element carries has to be baked into them here.
        self.text.transform_from(item_mark, line_mark, transform);
        self.elements.push(Element::Group(Group {
            transform,
            clip: group.clip.clone(),
            opacity: group.opacity.clamp(0.0, 1.0),
            children: inner,
            shadow: None,
            ..Group::default()
        }));
        Ok(())
    }

    fn shape(&mut self, shape: &ComposedShape, parent: Matrix) -> Result<(), LayoutError> {
        let transform = shape.transform.then(parent);
        let path = shape.geometry.to_path();
        let bounds = shape.geometry.bounds();
        let element = Element::Path(PathElement {
            path: Arc::new(path),
            transform,
            fill: shape.fill.clone(),
            stroke: shape.stroke.clone(),
            rule: shape.rule,
        });
        let element = match &shape.shadow {
            Some(shadow) => shadowed(vec![element], shadow.in_space(parent)),
            None => element,
        };
        self.elements.push(element);
        if let Some(target) = &shape.link
            && let Some(bounds) = bounds
        {
            self.push_link(transform.transform_rect(bounds), target);
        }
        if let Some(text) = &shape.text {
            let start = self.elements.len();
            self.flow(text, transform)?;
            let children = self.elements.split_off(start);
            if !children.is_empty() {
                let visual = match &shape.text_shadow {
                    Some(shadow) => vec![shadowed(children, shadow.in_space(parent))],
                    None => children,
                };
                if let Some(reflection) = &shape.text_reflection
                    && let Some(bounds) = ink_bounds(&visual)
                {
                    let opacity = reflection.opacity.clamp(0.0, 1.0) as f32;
                    let distance = reflection.distance.max(0.0);
                    if opacity > 0.0 && bounds.width > 0.0 && bounds.height > 0.0 {
                        let mirror = Matrix::scale(1.0, -1.0)
                            .then(Matrix::translate(0.0, 2.0 * bounds.bottom() + distance));
                        let top = bounds.bottom() + distance;
                        const BANDS: usize = 4;
                        let mut bands = Vec::with_capacity(BANDS);
                        for band in 0..BANDS {
                            let fraction = band as f64 / BANDS as f64;
                            let band_rect = Rect::new(
                                bounds.x,
                                top + bounds.height * fraction,
                                bounds.width,
                                bounds.height / BANDS as f64,
                            );
                            let fade = 1.0 - 0.8 * ((band as f64 + 0.5) / BANDS as f64);
                            let mirrored = Element::Group(Group {
                                transform: mirror,
                                children: visual.clone(),
                                ..Group::default()
                            });
                            bands.push(Element::Group(Group {
                                transform: Matrix::IDENTITY,
                                clip: Some(Arc::new(Clip {
                                    path: Arc::new(band_rect.to_path()),
                                    rule: FillRule::NonZero,
                                })),
                                opacity: opacity * fade as f32,
                                children: vec![mirrored],
                                ..Group::default()
                            }));
                        }
                        self.elements.push(Element::Group(Group {
                            transform: Matrix::IDENTITY,
                            clip: None,
                            opacity: 1.0,
                            children: bands,
                            ..Group::default()
                        }));
                    }
                }
                self.elements.extend(visual);
            }
        }
        Ok(())
    }

    fn image(&mut self, image: &ComposedImage, parent: Matrix) -> Result<(), LayoutError> {
        let transform = image.transform.then(parent);
        let Some(source) = self.document.resources.image(image.asset) else {
            self.warn(
                DiagnosticCode::Image,
                format!("composed image {} is missing", image.asset.get()),
            );
            return Ok(());
        };
        let asset = rehome_image(self.resources, source);
        let element = Element::Image(ImageElement {
            image: asset,
            rect: image.rect,
            transform,
            alpha: image.alpha.clamp(0.0, 1.0),
        });
        let element = match &image.shadow {
            Some(shadow) => shadowed(vec![element], shadow.in_space(parent)),
            None => element,
        };
        self.elements.push(element);
        if let Some(target) = &image.link
            && image.rect.width > 0.0
            && image.rect.height > 0.0
        {
            self.push_link(transform.transform_rect(image.rect), target);
        }
        Ok(())
    }

    fn table(&mut self, table: &ComposedTable, parent: Matrix) -> Result<(), LayoutError> {
        let transform = table.transform.then(parent);
        // A composed table is one flow block in a box the size of its own grid,
        // so cells, borders, shading and cell text reuse the page engine.
        let flow = FlowBox {
            extent: table_extent(&table.table),
            transform: Matrix::IDENTITY,
            insets: Insets::default(),
            anchor: VerticalAlign::Top,
            wrap: BoxWrap::Wrap,
            autofit: Autofit::None,
            writing_mode: WritingMode::Horizontal,
            columns: 1,
            blocks: vec![Block::Table(table.table.clone())],
            link: None,
            wordart: None,
        };
        let (boxed, _scale) = self.typeset_box(&flow)?;
        let FixedDocument { pages, report, .. } = boxed;
        self.report.extend(report.diagnostics);
        let Some(mut page) = pages.into_iter().next() else {
            return Ok(());
        };
        for element in &mut page.content.root.children {
            rehome_element(self.resources, element);
            apply_transform(element, transform);
        }
        self.elements.append(&mut page.content.root.children);
        self.text.append(page.text, transform);
        Ok(())
    }

    fn flow(&mut self, flow: &FlowBox, parent: Matrix) -> Result<(), LayoutError> {
        if flow.writing_mode != WritingMode::Horizontal {
            self.warn(
                DiagnosticCode::Unsupported,
                "vertical text in a flow box is laid out horizontally",
            );
        }
        let box_transform = flow.transform.then(parent);
        let box_rect = Rect::new(0.0, 0.0, flow.extent.width, flow.extent.height);
        if flow.blocks.is_empty() {
            if let Some(target) = &flow.link {
                self.push_link(box_transform.transform_rect(box_rect), target);
            }
            return Ok(());
        }

        let (boxed, scale) = self.typeset_box(flow)?;
        if scale < 1.0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!("text was shrunk to {:.0}% to fit its box", scale * 100.0),
            );
        }
        let FixedDocument { pages, report, .. } = boxed;
        self.report.extend(report.diagnostics);
        let Some(mut page) = pages.into_iter().next() else {
            return Ok(());
        };

        // The engine places the text at the top inset, so the free space left for
        // anchoring is measured from the laid-out content. WordArt instead
        // stretches its ink to fill the shape box. Trailing empty lines from
        // manual breaks or empty paragraphs take part in PowerPoint's anchored
        // text block even though they draw no glyphs.
        let content = group_bounds(&page.content.root.children);
        let trailing_blank = trailing_blank_height(flow);
        let transform = match wordart_fit(flow, &page.content.root.children, content) {
            Some(fit) => fit.then(box_transform),
            None => {
                let bottom_limit = flow.extent.height - flow.insets.bottom;
                let content_bottom = content.map(|bounds| bounds.bottom() + trailing_blank);
                let dy = match (flow.anchor, content_bottom) {
                    (VerticalAlign::Center, Some(bottom)) => (bottom_limit - bottom) * 0.5,
                    (VerticalAlign::Bottom, Some(bottom)) => bottom_limit - bottom,
                    _ => 0.0,
                };
                Matrix::translate(0.0, dy).then(box_transform)
            }
        };

        for element in &mut page.content.root.children {
            rehome_element(self.resources, element);
            apply_transform(element, transform);
        }
        self.elements.append(&mut page.content.root.children);
        self.text.append(page.text, transform);
        if let Some(target) = &flow.link {
            self.push_link(transform.transform_rect(box_rect), target);
        }
        Ok(())
    }

    /// Typeset a box's blocks, shrinking when asked to and the content overflows.
    fn typeset_box(&mut self, flow: &FlowBox) -> Result<(FixedDocument, f64), LayoutError> {
        let mut scale = 1.0;
        // The last attempt's blocks, so an unfittable shrink keeps its scale.
        let mut blocks = flow.blocks.clone();
        let mut fixed = self.typeset_box_at(flow, &blocks)?;
        if flow.autofit == Autofit::Shrink && fixed.pages.len() > 1 {
            let mut attempt = 1.0;
            while fixed.pages.len() > 1 && attempt > MIN_SHRINK_SCALE {
                attempt -= 0.1;
                let mut scaled = flow.blocks.clone();
                scale_blocks(&mut scaled, attempt);
                blocks = scaled;
                fixed = self.typeset_box_at(flow, &blocks)?;
                scale = attempt;
            }
        }
        if fixed.pages.len() > 1 {
            // Content that still does not fit keeps flowing past the box, the way
            // PowerPoint and Word draw overflow; a flow box is an anchor area,
            // not a clip. Re-typeset on one tall page so nothing is dropped.
            self.warn(
                DiagnosticCode::Geometry,
                "flow box content overflows its box; the overflow is drawn beyond it",
            );
            fixed = self.typeset_box_to(flow, &blocks, flow.extent.height + GROW_HEADROOM_MM)?;
        }
        Ok((fixed, scale))
    }

    fn typeset_box_at(
        &mut self,
        flow: &FlowBox,
        blocks: &[Block],
    ) -> Result<FixedDocument, LayoutError> {
        // A growable box takes whatever height its text needs, so it is typeset
        // into a page with room to spare and never paginates.
        let height = match flow.autofit {
            Autofit::Grow => flow.extent.height + GROW_HEADROOM_MM,
            _ => flow.extent.height,
        };
        self.typeset_box_to(flow, blocks, height)
    }

    fn typeset_box_to(
        &mut self,
        flow: &FlowBox,
        blocks: &[Block],
        height: f64,
    ) -> Result<FixedDocument, LayoutError> {
        let mut document = FlowDocument::new(Default::default());
        document.styles = self.styles.clone();
        if let Some(section) = document.sections.first_mut() {
            section.setup = PageSetup {
                width: Twips::from_mm(flow.extent.width),
                height: Twips::from_mm(height),
                margins: Margins {
                    top: Twips::from_mm(flow.insets.top),
                    right: Twips::from_mm(flow.insets.right),
                    bottom: Twips::from_mm(flow.insets.bottom),
                    left: Twips::from_mm(flow.insets.left),
                },
                header_distance: Twips::ZERO,
                footer_distance: Twips::ZERO,
                columns: flow.columns.max(1),
                column_gap: Twips::ZERO,
                title_page: false,
                even_and_odd_headers: false,
                ..PageSetup::default()
            };
            section.blocks = blocks.to_vec();
        }
        // Composed documents come from PresentationML, where paragraph
        // spacing before and after are added rather than collapsed and
        // default tab stops are one inch apart.
        let mut options = self.options.clone();
        options.additive_paragraph_spacing = true;
        options.default_tab_step = 25.4;
        crate::engine::layout_with_wrap(
            &document,
            &mut *self.fonts,
            options,
            flow.wrap == BoxWrap::NoWrap,
        )
    }

    fn push_link(&mut self, rect: Rect, target: &LinkTarget) {
        if !rect.is_finite() {
            return;
        }
        let page = Rect::new(0.0, 0.0, self.page_size.width, self.page_size.height);
        if !rect.intersects(page) {
            return;
        }
        self.links.push(LinkArea {
            rect,
            target: target.clone(),
        });
    }
}

#[derive(Default)]
struct TextAccumulator {
    items: Vec<TextItem>,
    lines: Vec<TextLine>,
}

impl TextAccumulator {
    fn append(&mut self, layer: TextLayer, transform: Matrix) {
        let item_start = self.items.len();
        let line_start = self.lines.len();
        let offset = u32::try_from(self.items.len()).unwrap_or(u32::MAX);
        for item in layer.items {
            self.items.push(item);
        }
        for mut line in layer.lines {
            line.items =
                (line.items.start.saturating_add(offset))..(line.items.end.saturating_add(offset));
            self.lines.push(line);
        }
        self.transform_from(item_start, line_start, transform);
    }

    /// Rewrite the page-space transform of the items appended since the given
    /// marks. Text items always live in page space, so an isolated group has to
    /// bake its own transform into them after its children are placed.
    fn transform_from(&mut self, item_start: usize, line_start: usize, transform: Matrix) {
        if transform == Matrix::IDENTITY {
            return;
        }
        for item in self.items.iter_mut().skip(item_start) {
            item.transform = item.transform.then(transform);
            item.bbox = transform.transform_rect(item.bbox);
        }
        for line in self.lines.iter_mut().skip(line_start) {
            line.bbox = transform.transform_rect(line.bbox);
            line.baseline = transform.transform_point(Point::new(0.0, line.baseline)).y;
        }
    }

    fn marks(&self) -> (usize, usize) {
        (self.items.len(), self.lines.len())
    }

    fn finish(self, page: usize) -> TextLayer {
        TextLayer {
            page,
            items: self.items,
            lines: self.lines,
        }
    }
}

fn apply_transform(element: &mut Element, transform: Matrix) {
    match element {
        Element::Group(group) => group.transform = group.transform.then(transform),
        Element::Path(path) => path.transform = path.transform.then(transform),
        Element::Text(text) => text.transform = text.transform.then(transform),
        Element::Image(image) => image.transform = image.transform.then(transform),
        Element::Annotation(annotation) => {
            let rect = transform.transform_rect(annotation.info.rect);
            let base = Matrix::translate(-rect.x, -rect.y)
                .then(transform)
                .then(Matrix::translate(
                    annotation.info.rect.x,
                    annotation.info.rect.y,
                ));
            annotation.appearance.transform = annotation.appearance.transform.then(base);
            annotation.info.rect = rect;
        }
        Element::OptionalContent(optional) => {
            for child in &mut optional.children {
                apply_transform(child, transform);
            }
        }
        _ => {}
    }
}

fn rehome_element(store: &mut ResourceStore, element: &mut Element) {
    match element {
        Element::Group(group) => {
            for child in &mut group.children {
                rehome_element(store, child);
            }
        }
        Element::Text(text) => {
            text.font = rehome_font(store, &text.font);
        }
        Element::Image(image) => {
            image.image = rehome_image(store, &image.image);
        }
        Element::Annotation(annotation) => {
            for child in &mut annotation.appearance.children {
                rehome_element(store, child);
            }
        }
        Element::OptionalContent(optional) => {
            for child in &mut optional.children {
                rehome_element(store, child);
            }
        }
        Element::Path(_) => {}
        _ => {}
    }
}

fn rehome_font(store: &mut ResourceStore, font: &Arc<FontAsset>) -> Arc<FontAsset> {
    if let Some(existing) = store.fonts().find(|candidate| {
        candidate.face_index() == font.face_index()
            && candidate.data() == font.data()
            && candidate.font_name == font.font_name
            && candidate.family == font.family
            && candidate.postscript_name == font.postscript_name
    }) {
        return Arc::clone(existing);
    }
    let mut asset = FontAsset::new(Arc::clone(&font.data), font.face_index());
    if let Some(name) = &font.font_name {
        asset = asset.with_font_name(name.clone());
    }
    if let Some(family) = &font.family {
        asset = asset.with_family(family.clone());
    }
    if let Some(name) = &font.postscript_name {
        asset = asset.with_postscript_name(name.clone());
    }
    let id = store.add_font_asset(asset);
    store.font(id).map_or_else(|| Arc::clone(font), Arc::clone)
}

fn rehome_image(store: &mut ResourceStore, image: &Arc<ImageAsset>) -> Arc<ImageAsset> {
    if let Some(existing) = store.images().find(|candidate| {
        candidate.format == image.format
            && candidate.encoded == image.encoded
            && candidate.pixel_width == image.pixel_width
            && candidate.pixel_height == image.pixel_height
            && candidate.dpi == image.dpi
            && candidate.effects == image.effects
    }) {
        return Arc::clone(existing);
    }
    let mut asset = ImageAsset::new(
        image.format,
        Arc::clone(&image.encoded),
        image.pixel_width,
        image.pixel_height,
    );
    if let Some((x, y)) = image.dpi {
        asset = asset.with_dpi(x, y);
    }
    if let Some(mask) = &image.mask {
        let mask = rehome_image(store, mask);
        asset = asset.with_mask(mask);
    }
    if !image.effects.is_empty() {
        asset = asset.with_effects(image.effects.clone());
    }
    let id = store.add_image(asset);
    store
        .image(id)
        .map_or_else(|| Arc::clone(image), Arc::clone)
}

/// The transform that fits a laid-out WordArt page into its box: the ink of the
/// text (glyph outlines) is stretched to fill the box, with a shear
/// approximating the slanted warps. Returns `None` for an ordinary text box or
/// when there is nothing to measure.
fn wordart_fit(flow: &FlowBox, children: &[Element], fallback: Option<Rect>) -> Option<Matrix> {
    let wordart = flow.wordart?;
    let bounds = ink_bounds(children).or(fallback)?;
    if !(bounds.width > 1e-6 && bounds.height > 1e-6) {
        return None;
    }
    // The slanted warps are approximated by a shear: the baseline rises to the
    // right (`b` below zero) and the glyph stems lean right (`c` below zero).
    let warp = match wordart {
        WordArt::Plain => Matrix::IDENTITY,
        WordArt::SlantUp => Matrix::new(1.0, -0.10, -0.18, 1.0, 0.0, 0.0),
        WordArt::FadeUp => Matrix::new(1.0, -0.07, -0.22, 1.0, 0.0, 0.0),
    };
    let warped = warp.transform_rect(bounds);
    if !(warped.width > 1e-6 && warped.height > 1e-6) {
        return None;
    }
    // `textFadeUp` leaves small side margins in the reference; the plain and
    // slant-up warps fill the whole width.
    let (fit_width, offset_x) = match wordart {
        WordArt::FadeUp => (flow.extent.width * 0.87, flow.extent.width * 0.065),
        _ => (flow.extent.width, 0.0),
    };
    Some(
        warp.then(Matrix::translate(-warped.x, -warped.y))
            .then(Matrix::scale(
                fit_width / warped.width,
                flow.extent.height / warped.height,
            ))
            .then(Matrix::translate(offset_x, 0.0)),
    )
}

/// The height of empty lines at the end of a flow box: trailing manual line
/// breaks and trailing empty paragraphs still occupy lines in the anchored
/// text block even though they draw no glyphs.
fn trailing_blank_height(flow: &FlowBox) -> f64 {
    let mut height = 0.0;
    for block in flow.blocks.iter().rev() {
        let Block::Paragraph(paragraph) = block else {
            break;
        };
        let mut visible = false;
        for run in paragraph.runs.iter().rev() {
            match run {
                Inline::Text(text) => {
                    let breaks = text.text.chars().rev().take_while(|ch| *ch == '\n').count();
                    if breaks > 0 {
                        height += blank_line_height(&text.style, &paragraph.style) * breaks as f64;
                    }
                    if !text.text.trim_end_matches('\n').is_empty() {
                        visible = true;
                        break;
                    }
                }
                Inline::Image(_)
                | Inline::Math(_)
                | Inline::Field(_)
                | Inline::Link(_)
                | Inline::Note(_) => {
                    visible = true;
                    break;
                }
                _ => {}
            }
        }
        if paragraph.runs.is_empty() {
            if let Some(mark) = &paragraph.mark {
                height += blank_line_height(mark, &paragraph.style);
            }
            continue;
        }
        if visible {
            break;
        }
        // A paragraph made only of breaks: its last empty line is the one the
        // trailing-break wording above already counted, and leading breaks are
        // dropped by the line breaker.
        break;
    }
    height
}

/// The line height an empty line takes for a character and paragraph style.
fn blank_line_height(style: &TextStyle, paragraph: &ParaStyle) -> f64 {
    let single = style.size.to_mm() * 1.2;
    let height = match paragraph.line_spacing {
        LineSpacing::Single => single,
        LineSpacing::Multiple(factor) | LineSpacing::MultipleEm(factor) => single * factor,
        LineSpacing::Exact(value) => value.to_mm(),
        LineSpacing::AtLeast(value) => single.max(value.to_mm()),
        _ => single,
    };
    height.max(0.0)
}

/// The ink bounds of laid-out elements: glyph outlines for text, geometry for
/// paths and pictures, combined through group transforms.
pub(crate) fn ink_bounds(children: &[Element]) -> Option<Rect> {
    children
        .iter()
        .filter_map(ink_element_bounds)
        .reduce(union_rect)
}

fn ink_element_bounds(element: &Element) -> Option<Rect> {
    match element {
        Element::Text(text) => {
            let face = ttf_parser::Face::parse(&text.font.data, text.font.face_index).ok()?;
            let units = f64::from(face.units_per_em());
            if units <= 0.0 {
                return None;
            }
            let scale = text.font_size / units;
            let mut ink: Option<Rect> = None;
            for glyph in &text.run.glyphs {
                let Some(id) = u16::try_from(glyph.id).ok() else {
                    continue;
                };
                let Some(bbox) = face.glyph_bounding_box(ttf_parser::GlyphId(id)) else {
                    continue;
                };
                let left = glyph.x + f64::from(bbox.x_min) * scale;
                let right = glyph.x + f64::from(bbox.x_max) * scale;
                let top = glyph.y - f64::from(bbox.y_max) * scale;
                let bottom = glyph.y - f64::from(bbox.y_min) * scale;
                let rect = Rect::new(
                    left.min(right),
                    top.min(bottom),
                    (right - left).abs(),
                    (bottom - top).abs(),
                );
                ink = Some(match ink {
                    Some(current) => union_rect(current, rect),
                    None => rect,
                });
            }
            Some(text.transform.transform_rect(ink?))
        }
        Element::Group(group) => {
            ink_bounds(&group.children).map(|bounds| group.transform.transform_rect(bounds))
        }
        _ => element_bounds(element),
    }
}

fn group_bounds(children: &[Element]) -> Option<Rect> {
    children
        .iter()
        .filter_map(element_bounds)
        .reduce(union_rect)
}

fn element_bounds(element: &Element) -> Option<Rect> {
    match element {
        Element::Path(path) => path
            .path
            .bounds()
            .map(|bounds| path.transform.transform_rect(bounds)),
        Element::Text(text) => {
            let first = text.run.glyphs.first()?;
            let mut min_x = first.x;
            let mut max_x = first.x + first.advance;
            let mut baseline = first.y;
            for glyph in text.run.glyphs.iter().skip(1) {
                min_x = min_x.min(glyph.x);
                max_x = max_x.max(glyph.x + glyph.advance);
                baseline = baseline.max(glyph.y);
            }
            let height = text.font_size.max(0.1);
            let local = Rect::new(min_x, baseline - height, (max_x - min_x).max(0.1), height);
            Some(text.transform.transform_rect(local))
        }
        Element::Image(image) => {
            if image.rect.width <= 0.0 || image.rect.height <= 0.0 {
                return None;
            }
            Some(image.transform.transform_rect(image.rect))
        }
        Element::Group(group) => {
            group_bounds(&group.children).map(|bounds| group.transform.transform_rect(bounds))
        }
        Element::Annotation(annotation) => {
            let bounds = group_bounds(&annotation.appearance.children)?;
            let local = annotation.appearance.transform.transform_rect(bounds);
            Some(
                Matrix::translate(annotation.info.rect.x, annotation.info.rect.y)
                    .transform_rect(local),
            )
        }
        Element::OptionalContent(optional) => group_bounds(&optional.children),
        _ => None,
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect::new(x, y, right - x, bottom - y)
}

/// Scale the text metrics of a block list, for `autofit = shrink`.
fn scale_blocks(blocks: &mut [Block], scale: f64) {
    for block in blocks {
        scale_block(block, scale);
    }
}

fn scale_block(block: &mut Block, scale: f64) {
    match block {
        Block::Paragraph(paragraph) => scale_paragraph(paragraph, scale),
        Block::Table(table) => {
            for row in &mut table.rows {
                for cell in &mut row.cells {
                    scale_blocks(&mut cell.blocks, scale);
                }
            }
        }
        Block::Floating(floating) => scale_block(&mut floating.block, scale),
        Block::Row(row) => {
            row.gap = scale_twips(row.gap, scale);
            for cell in &mut row.cells {
                cell.width = scale_twips(cell.width, scale);
                for block in &mut cell.blocks {
                    scale_block(block, scale);
                }
            }
        }
        Block::Columns(columns) => {
            columns.column_gap = scale_twips(columns.column_gap, scale);
            for block in &mut columns.blocks {
                scale_block(block, scale);
            }
        }
        _ => {}
    }
}

fn scale_paragraph(paragraph: &mut Paragraph, scale: f64) {
    scale_para_style(&mut paragraph.style, scale);
    for inline in &mut paragraph.runs {
        scale_inline(inline, scale);
    }
}

fn scale_inline(inline: &mut Inline, scale: f64) {
    match inline {
        Inline::Text(run) => scale_text_style(&mut run.style, scale),
        Inline::Link(link) => {
            for inner in &mut link.runs {
                scale_inline(inner, scale);
            }
        }
        Inline::Math(math) => scale_text_style(&mut math.style, scale),
        _ => {}
    }
}

/// Scale the spacing of a paragraph for `autofit = shrink`.
///
/// Keep this in sync with [`ofdbox_folio_ir::ParaStyle`]: every length that takes
/// part in the vertical rhythm has to be scaled here, otherwise a shrunk box
/// keeps full-size spacing and overflows again. Adding a length field to
/// `ParaStyle` means adding a line below; the compiler will not catch it, but
/// `tests/composed.rs` pins the behaviour of the fields handled here.
fn scale_para_style(style: &mut ParaStyle, scale: f64) {
    style.space_before = scale_twips(style.space_before, scale);
    style.space_after = scale_twips(style.space_after, scale);
    style.line_spacing = match style.line_spacing {
        LineSpacing::Exact(value) => LineSpacing::Exact(scale_twips(value, scale)),
        LineSpacing::AtLeast(value) => LineSpacing::AtLeast(scale_twips(value, scale)),
        other => other,
    };
}

/// Scale a run's text metrics for `autofit = shrink`.
///
/// Same rule as [`scale_para_style`]: a length added to
/// [`ofdbox_folio_ir::TextStyle`] belongs here.
fn scale_text_style(style: &mut TextStyle, scale: f64) {
    style.size = scale_twips(style.size, scale);
    style.letter_spacing = scale_twips(style.letter_spacing, scale);
}

fn scale_twips(value: Twips, scale: f64) -> Twips {
    Twips::new((value.0 as f64 * scale).round() as i64)
}
