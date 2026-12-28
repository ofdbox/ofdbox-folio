//! `p:graphicFrame` tables and charts.
//!
//! A table is a frame (`p:xfrm` places it) around `a:tbl`: a grid of column
//! widths, rows with a declared height, and cells that carry their own text,
//! fill, borders and merges. The cell text is ordinary PresentationML text, so it
//! goes through the same reader as a shape's body and becomes Flow IR blocks;
//! the composed table then rides on the Flow IR table so the page engine can
//! typeset it. The built-in `Medium Style 2 - Accent 1` table style (the one
//! PowerPoint gives new tables) is applied from the row and column flags; other
//! styles with those flags use a theme-accent approximation, or a plain grey
//! grid when no theme accent is available.
//!
//! A chart frame (`a:graphicData` with the chart URI) hands its relationship id
//! to the resolver and turns the chart part into composed items.

use ofdbox_folio_ir::flow::{
    Border, BorderStyle, Cell, Column, ColumnWidth, Margins, Row, RowHeightRule, Table,
    TableBorders, TableLook, TableWidth, VMerge, VerticalAlign,
};
use ofdbox_folio_ir::{
    Block, ComposedGroup, ComposedItem, ComposedTable, DiagnosticCode, Inline, Matrix, Rgba, Size,
    Twips,
};
use quick_xml::events::Event;

use crate::PptxError;
use crate::presentation::emu_to_mm;
use crate::shape::ParseCtx;
use crate::theme::apply_color_transform;
use crate::xml::{XmlReader, attr, attr_prefixed, attr_u64, read_text, skip_element, xml_error};

/// The built-in table style PowerPoint gives a new table: Medium Style 2,
/// Accent 1.
const MEDIUM_STYLE_2_ACCENT_1: &str = "{5c22544a-7ee6-4342-b048-85bdc9fd1c3a}";

/// The flags `a:tblPr` carries: which bands the style paints.
#[derive(Clone, Copy, Default)]
struct TableFlags {
    first_row: bool,
    band_row: bool,
}

/// Read a graphic frame; a table becomes a composed table, a chart becomes a
/// group of composed items laid out in the frame, and any other frame (a
/// diagram) is counted and skipped.
pub(crate) fn read_frame(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve: crate::slide::ImageResolver<'_>,
) -> Result<Option<ComposedItem>, PptxError> {
    Ok(read_frame_scaled(reader, ctx, resolve, 1.0, 1.0)?.map(|(item, _)| item))
}

/// Read a `p:graphicFrame` inside a group whose child space is scaled onto its
/// box. The boolean in the result says the item is a chart already laid out in
/// display millimetres, which the group's scale compensation must leave alone.
pub(crate) fn read_frame_scaled(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve: crate::slide::ImageResolver<'_>,
    scale_x: f64,
    scale_y: f64,
) -> Result<Option<(ComposedItem, bool)>, PptxError> {
    let mut xfrm: Option<crate::shape::Xfrm> = None;
    let mut table = None;
    let mut chart_rel: Option<String> = None;
    let mut diagram_rel: Option<String> = None;
    // An embedded OLE object (`p:oleObj`) has no drawing of its own here; the
    // `<mc:Fallback>` branch carries a preview `p:pic` for viewers that cannot
    // activate the object. Draw that picture when there is one.
    let mut preview: Option<ComposedItem> = None;
    let mut saw_preview = false;
    let mut embedded_object = false;
    let mut ole_spid: Option<String> = None;
    // `a:graphic` and `a:graphicData` are the only children this descends into,
    // so a depth counter is enough to know which end tag closes the frame.
    let mut depth = 0_usize;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "graphic" | "graphicData" | "AlternateContent" | "Choice" | "Fallback" => {
                    depth += 1;
                }
                "oleObj" => {
                    embedded_object = true;
                    ole_spid = attr(&element, "spid");
                    depth += 1;
                }
                "pic" => {
                    saw_preview = true;
                    if preview.is_none() {
                        preview = crate::slide::parse_picture(reader, ctx, resolve)?;
                    } else {
                        skip_element(reader, &element)?;
                    }
                }
                "xfrm" => {
                    xfrm = Some(crate::shape::parse_xfrm(reader, &element, true)?);
                }
                "tbl" => table = Some(parse_table(reader, ctx)?),
                "chart" => {
                    chart_rel = chart_reference(&element);
                    skip_element(reader, &element)?;
                }
                "diagram" => skip_element(reader, &element)?,
                "relIds" => {
                    diagram_rel = diagram_rel
                        .take()
                        .or_else(|| attr_prefixed(&element, "dm"))
                        .or_else(|| attr(&element, "dm"));
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(element) => match element.local_name().as_ref() {
                "chart" => chart_rel = chart_reference(&element),
                "oleObj" => {
                    embedded_object = true;
                    ole_spid = attr(&element, "spid");
                }
                "relIds" => {
                    diagram_rel = diagram_rel
                        .take()
                        .or_else(|| attr_prefixed(&element, "dm"))
                        .or_else(|| attr(&element, "dm"));
                }
                _ => {}
            },
            Event::End(_) => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            Event::Eof => {
                return Err(PptxError::Structure(
                    "p:graphicFrame has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
    if let Some(table) = table {
        let mut composed = ComposedTable::new(table);
        if let Some(offset) = xfrm.map(|xfrm| xfrm.offset) {
            composed.transform = Matrix::translate(offset.x, offset.y);
        }
        return Ok(Some((ComposedItem::Table(composed), false)));
    }
    if let Some(picture) = preview {
        return Ok(Some((picture, false)));
    }
    if embedded_object {
        // A fallback `p:pic` is reported by the caller's picture arms; when
        // there is none, PowerPoint's VML drawing holds the object's preview.
        if !saw_preview {
            if let Some(spid) = ole_spid.as_deref() {
                match resolve(crate::slide::PartRequest::OlePreview { spid }) {
                    Ok(crate::slide::Part::OlePreview(preview)) => {
                        let frame = xfrm.unwrap_or_default();
                        let item = crate::slide::compose_ole_preview(&preview, frame, ctx);
                        return Ok(Some((item, false)));
                    }
                    Ok(_) => {}
                    Err(message) => {
                        ctx.warn(DiagnosticCode::Image, message);
                        return Ok(None);
                    }
                }
            }
            ctx.warn(
                DiagnosticCode::Approximation,
                "an embedded object has no preview picture; it was not drawn",
            );
        }
        return Ok(None);
    }
    if let Some(data_rel_id) = diagram_rel {
        let frame = xfrm.unwrap_or_default();
        return match resolve(crate::slide::PartRequest::DiagramDrawing {
            data_rel_id: &data_rel_id,
        }) {
            Ok(crate::slide::Part::DiagramDrawing(xml)) => {
                let children = crate::slide::read_diagram_drawing(&xml, ctx, resolve)?;
                if children.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((
                        ComposedItem::Group(ComposedGroup {
                            transform: frame.matrix(),
                            clip: None,
                            opacity: 1.0,
                            children,
                        }),
                        false,
                    )))
                }
            }
            Ok(_) => {
                ctx.warn(
                    DiagnosticCode::Approximation,
                    "a diagram's relationship names another part; the diagram was skipped",
                );
                ctx.skipped_frames += 1;
                Ok(None)
            }
            Err(message) => {
                ctx.warn(DiagnosticCode::Approximation, message);
                ctx.skipped_frames += 1;
                Ok(None)
            }
        };
    }
    let Some(rel_id) = chart_rel else {
        return Ok(None);
    };
    let frame = xfrm.unwrap_or_default();
    let scaled = (scale_x - 1.0).abs() > 1e-9 || (scale_y - 1.0).abs() > 1e-9;
    // A frame inside a scaled group counts in the group's child units, so it
    // can measure well under a millimetre while showing large on the page.
    // A chart at the page level that small is invisible anyway; inside a
    // scaled group the scale below turns the frame into display millimetres.
    if !scaled && (frame.extent.width < 1.0 || frame.extent.height < 1.0) {
        ctx.warn(
            DiagnosticCode::Approximation,
            "a chart frame smaller than a millimetre is not drawn",
        );
        ctx.skipped_frames += 1;
        return Ok(None);
    }
    let extent = if scaled {
        Size::new(frame.extent.width * scale_x, frame.extent.height * scale_y)
    } else {
        frame.extent
    };
    match resolve(crate::slide::PartRequest::Chart { rel_id: &rel_id }) {
        Ok(crate::slide::Part::Chart(xml)) => {
            let mut items = crate::chart::read(&xml, extent, ctx)?.unwrap_or_default();
            if let Ok(crate::slide::Part::ChartUserShapes(shapes)) =
                resolve(crate::slide::PartRequest::ChartUserShapes { rel_id: &rel_id })
                && !shapes.is_empty()
            {
                items.extend(crate::slide::read_chart_user_shapes(&shapes, ctx, resolve)?);
            }
            if items.is_empty() {
                ctx.skipped_frames += 1;
                return Ok(None);
            }
            // Chart items are laid out in display millimetres, so inside a
            // scaled group the wrapper maps display back to child units;
            // the group matrix then scales them up again.
            let transform = if scaled {
                Matrix::scale(1.0 / scale_x, 1.0 / scale_y).then(frame.matrix())
            } else {
                frame.matrix()
            };
            Ok(Some((
                ComposedItem::Group(ComposedGroup {
                    transform,
                    clip: None,
                    opacity: 1.0,
                    children: items,
                }),
                scaled,
            )))
        }
        Ok(crate::slide::Part::Image(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a chart's relationship names a picture; the chart was skipped",
            );
            ctx.skipped_frames += 1;
            Ok(None)
        }
        Ok(crate::slide::Part::DiagramDrawing(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a chart's relationship names a diagram; the chart was skipped",
            );
            ctx.skipped_frames += 1;
            Ok(None)
        }
        Ok(crate::slide::Part::OlePreview(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a chart's relationship names an OLE preview; the chart was skipped",
            );
            ctx.skipped_frames += 1;
            Ok(None)
        }
        Ok(crate::slide::Part::ChartUserShapes(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a chart's relationship names chart user shapes; the chart was skipped",
            );
            ctx.skipped_frames += 1;
            Ok(None)
        }
        Err(message) => {
            ctx.warn(DiagnosticCode::Image, message);
            ctx.skipped_frames += 1;
            Ok(None)
        }
    }
}

/// The relationship id of a `c:chart` element.
fn chart_reference(element: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    attr_prefixed(element, "id").or_else(|| attr(element, "id"))
}

fn parse_table(reader: &mut XmlReader<'_>, ctx: &mut ParseCtx) -> Result<Table, PptxError> {
    let mut columns: Vec<Column> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut header_rows = 0_u32;
    let mut style_id = None;
    let mut flags = TableFlags::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "tblPr" => {
                    let (id, parsed) = parse_table_properties(reader, &element)?;
                    if parsed.first_row {
                        header_rows = 1;
                    }
                    style_id = id;
                    flags = parsed;
                }
                "tblGrid" => parse_grid(reader, &mut columns)?,
                "tr" => rows.push(parse_row(reader, ctx, &element)?),
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(element) => {
                if element.local_name().as_ref() == "gridCol" {
                    push_column(&element, &mut columns);
                }
            }
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:tbl has no end tag".to_owned()));
            }
            _ => {}
        }
    }

    let width = columns
        .iter()
        .map(|column| match column.width {
            ColumnWidth::Twips(width) => width,
            _ => Twips::ZERO,
        })
        .fold(Twips::ZERO, |sum, width| sum + width);
    let mut table = Table {
        columns,
        rows,
        header_rows,
        borders: TableBorders::default(),
        cell_padding: Margins {
            top: cell_padding_y(),
            right: cell_padding_x(),
            bottom: cell_padding_y(),
            left: cell_padding_x(),
        },
        alignment: ofdbox_folio_ir::Align::Left,
        indent: Twips::ZERO,
        width: TableWidth::Twips(width),
        autofit: false,
        look: TableLook::default(),
        style_id: None,
    };
    apply_table_style(
        &mut table,
        style_id.as_deref(),
        flags,
        crate::shape::scheme_color(ctx, "accent1"),
        ctx,
    );
    Ok(table)
}

/// Apply a known built-in table style, or a theme-accent approximation when an
/// unknown style requests header/banding flags. Without a theme accent the
/// fallback remains the plain grid.
fn apply_table_style(
    table: &mut Table,
    style_id: Option<&str>,
    flags: TableFlags,
    accent: Option<Rgba>,
    ctx: &mut ParseCtx,
) {
    let known = style_id.map(|id| {
        id.trim()
            .trim_matches(|c: char| c == '{' || c == '}')
            .to_ascii_lowercase()
    });
    let medium = known.as_deref()
        == Some(MEDIUM_STYLE_2_ACCENT_1.trim_matches(|c: char| c == '{' || c == '}'));
    if medium && let Some(accent) = accent {
        apply_medium_style_2(table, accent, flags);
    } else if (flags.first_row || flags.band_row)
        && let Some(accent) = accent
        && style_id.is_some()
    {
        apply_medium_style_2(table, accent, flags);
        ctx.table_styles_ignored += 1;
    } else if style_id.is_some() {
        // A table style this reader does not know: draw a plain grid so the
        // table stays readable, and say so.
        apply_plain_grid(table);
        ctx.table_styles_ignored += 1;
    }
}

/// Draw a plain grey grid over the cells, for tables whose style is unknown.
fn apply_plain_grid(table: &mut Table) {
    let line = Border {
        width: Twips::from_pt(0.5),
        color: Rgba::new(0xA6, 0xA6, 0xA6, 255),
        style: BorderStyle::Solid,
    };
    table.borders = TableBorders {
        outer: Some(line.clone()),
        horizontal: Some(line.clone()),
        vertical: Some(line),
    };
}

/// Apply PowerPoint's built-in `Medium Style 2 - Accent 1` table style: an
/// accent-filled header row with white bold text, banded rows tinted 40 % and
/// 20 % of the accent colour, and thin white rules between the cells.
fn apply_medium_style_2(table: &mut Table, accent: Rgba, flags: TableFlags) {
    let white = Rgba::new(255, 255, 255, 255);
    let rule = Border {
        width: Twips::from_pt(1.0),
        color: white.clone(),
        style: BorderStyle::Solid,
    };
    table.borders = TableBorders {
        outer: Some(rule.clone()),
        horizontal: Some(rule.clone()),
        vertical: Some(rule),
    };
    // The band fills are tints of the accent colour in linear light.
    let band_one = apply_color_transform(accent.clone(), "tint", 40_000);
    let band_two = apply_color_transform(accent.clone(), "tint", 20_000);
    let header_rows = usize::try_from(table.header_rows).unwrap_or(0);
    for (row_index, row) in table.rows.iter_mut().enumerate() {
        let header = row_index < header_rows;
        let band = if flags.band_row && !header {
            let position = row_index - header_rows;
            Some(if position % 2 == 0 {
                band_one.clone()
            } else {
                band_two.clone()
            })
        } else {
            None
        };
        for cell in row.cells.iter_mut() {
            if header {
                if cell.shading.is_none() {
                    cell.shading = Some(accent.clone());
                }
                for block in &mut cell.blocks {
                    if let Block::Paragraph(paragraph) = block {
                        for run in &mut paragraph.runs {
                            if let Inline::Text(run) = run {
                                run.style.color = white.clone();
                                run.style.bold = true;
                            }
                        }
                    }
                }
                // The header row is separated from the body by a thicker rule.
                cell.borders.bottom = Some(Border {
                    width: Twips::from_pt(2.25),
                    color: white.clone(),
                    style: BorderStyle::Solid,
                });
            } else if let Some(ref band) = band
                && cell.shading.is_none()
            {
                cell.shading = Some(band.clone());
            }
        }
    }
}

/// PowerPoint's default cell padding: 0.1 in sideways, 0.05 in vertically.
fn cell_padding_x() -> Twips {
    Twips::from_mm(2.54)
}

fn cell_padding_y() -> Twips {
    Twips::from_mm(1.27)
}

/// Read `a:tblPr`, returning the table style id when it names one and the
/// banding flags that style applies.
fn parse_table_properties(
    reader: &mut XmlReader<'_>,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<(Option<String>, TableFlags), PptxError> {
    let flag = |name: &str| on(attr(element, name).as_deref().unwrap_or_default());
    let flags = TableFlags {
        first_row: flag("firstRow"),
        band_row: flag("bandRow"),
    };
    let mut style_id = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "tableStyleId" => {
                    let text = read_text(reader)?;
                    let text = text.trim();
                    if !text.is_empty() {
                        style_id = Some(text.to_owned());
                    }
                }
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(_) => {}
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:tblPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok((style_id, flags))
}

fn parse_grid(reader: &mut XmlReader<'_>, columns: &mut Vec<Column>) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => {
                if element.local_name().as_ref() == "gridCol" {
                    push_column(&element, columns);
                    skip_element(reader, &element)?;
                } else {
                    skip_element(reader, &element)?;
                }
            }
            Event::Empty(element) => {
                if element.local_name().as_ref() == "gridCol" {
                    push_column(&element, columns);
                }
            }
            Event::End(_) => return Ok(()),
            Event::Eof => {
                return Err(PptxError::Structure("a:tblGrid has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn push_column(element: &quick_xml::events::BytesStart<'_>, columns: &mut Vec<Column>) {
    let width = attr_u64(element, "w")
        .map(|width| Twips::from_mm(emu_to_mm(i64::try_from(width).unwrap_or(0))))
        .unwrap_or(Twips::ZERO);
    columns.push(Column {
        width: ColumnWidth::Twips(width),
    });
}

fn parse_row(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<Row, PptxError> {
    let mut row = Row::new(Vec::new());
    if let Some(height) = attr_u64(element, "h") {
        row.height = Some(Twips::from_mm(emu_to_mm(
            i64::try_from(height).unwrap_or(0),
        )));
        row.height_rule = RowHeightRule::AtLeast;
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => {
                if element.local_name().as_ref() == "tc" {
                    if let Some(cell) = parse_cell(reader, ctx, &element)? {
                        row.cells.push(cell);
                    }
                } else {
                    skip_element(reader, &element)?;
                }
            }
            Event::Empty(element) => {
                if element.local_name().as_ref() == "tc" {
                    row.cells.push(Cell::default());
                }
            }
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:tr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok(row)
}

fn parse_cell(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<Option<Cell>, PptxError> {
    let mut cell = Cell::default();
    // Merges are attributes of `a:tc` itself, not of its properties.
    let span = attr_u64(element, "gridSpan").unwrap_or(1).max(1) as u32;
    let row_span = attr_u64(element, "rowSpan").unwrap_or(1).max(1) as u32;
    let merged_away = on(attr(element, "hMerge").as_deref().unwrap_or_default());
    let merged_down = on(attr(element, "vMerge").as_deref().unwrap_or_default());
    let mut padding: Option<Margins> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "tcPr" => {
                    cell.vertical_align = match attr(&element, "anchor").as_deref() {
                        Some("ctr") => VerticalAlign::Center,
                        Some("b") => VerticalAlign::Bottom,
                        _ => VerticalAlign::Top,
                    };
                    padding = Some(cell_margins(&element));
                    parse_cell_properties(reader, ctx, &mut cell)?;
                }
                "txBody" => {
                    let body = crate::text::parse_tx_body(reader, ctx, None, None)?;
                    cell.blocks = body.blocks;
                }
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(_) => {}
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:tc has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    // PowerPoint keeps a cell for every slot of a merge and marks the covered
    // ones; Flow IR drops a horizontal continuation and keeps a vertical one.
    if merged_away {
        return Ok(None);
    }
    cell.span = span;
    cell.v_merge = if merged_down {
        VMerge::Continue
    } else if row_span > 1 {
        VMerge::Restart
    } else {
        VMerge::None
    };
    cell.padding = padding;
    Ok(Some(cell))
}

fn cell_margins(element: &quick_xml::events::BytesStart<'_>) -> Margins {
    let side = |name: &str, default: Twips| {
        attr_u64(element, name)
            .map(|value| Twips::from_mm(emu_to_mm(i64::try_from(value).unwrap_or(0))))
            .unwrap_or(default)
    };
    Margins {
        top: side("marT", cell_padding_y()),
        right: side("marR", cell_padding_x()),
        bottom: side("marB", cell_padding_y()),
        left: side("marL", cell_padding_x()),
    }
}

fn parse_cell_properties(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    cell: &mut Cell,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "lnL" | "lnR" | "lnT" | "lnB" => {
                    let border = parse_border(reader, ctx, &element)?;
                    match element.local_name().as_ref() {
                        "lnL" => cell.borders.left = border,
                        "lnR" => cell.borders.right = border,
                        "lnT" => cell.borders.top = border,
                        _ => cell.borders.bottom = border,
                    }
                }
                "solidFill" => {
                    if let Some(color) = crate::shape::parse_first_color(reader, ctx)? {
                        cell.shading = Some(color);
                    }
                }
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(element) => {
                if element.local_name().as_ref() == "noFill" {
                    cell.shading = None;
                }
            }
            Event::End(_) => return Ok(()),
            Event::Eof => {
                return Err(PptxError::Structure("a:tcPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_border(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<Option<Border>, PptxError> {
    let width = attr_u64(element, "w")
        .map(|width| Twips::from_mm(emu_to_mm(i64::try_from(width).unwrap_or(0))))
        .unwrap_or_else(|| Twips::from_pt(0.5));
    let mut color = Rgba::BLACK;
    let mut style = BorderStyle::Solid;
    let mut drawn = true;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(child) => match child.local_name().as_ref() {
                "solidFill" => {
                    if let Some(value) = crate::shape::parse_first_color(reader, ctx)? {
                        color = value;
                    }
                }
                "noFill" => {
                    drawn = false;
                    skip_element(reader, &child)?;
                }
                "prstDash" => {
                    style = border_style(&attr(&child, "val").unwrap_or_default());
                    skip_element(reader, &child)?;
                }
                _ => skip_element(reader, &child)?,
            },
            Event::Empty(child) => match child.local_name().as_ref() {
                "noFill" => drawn = false,
                "prstDash" => style = border_style(&attr(&child, "val").unwrap_or_default()),
                _ => {}
            },
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:ln has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok(drawn.then_some(Border {
        width,
        color,
        style,
    }))
}

fn border_style(value: &str) -> BorderStyle {
    match value {
        "dash" | "sysDash" | "lgDash" => BorderStyle::Dashed,
        "dot" | "sysDot" => BorderStyle::Dotted,
        "dbl" | "thickThinSmallGap" | "thinThickSmallGap" => BorderStyle::Double,
        _ => BorderStyle::Solid,
    }
}

fn on(value: &str) -> bool {
    matches!(value.trim(), "1" | "true" | "on")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xml::XmlReader;

    const FRAME: &str = r#"<p:graphicFrame
        xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
        xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
      <p:nvGraphicFramePr><p:cNvPr id="20" name="Table 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
      <p:xfrm><a:off x="914400" y="1800000"/><a:ext cx="5486400" cy="1200000"/></p:xfrm>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table">
        <a:tbl>
          <a:tblPr firstRow="1"><a:tableStyleId>{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}</a:tableStyleId></a:tblPr>
          <a:tblGrid><a:gridCol w="2743200"/><a:gridCol w="2743200"/></a:tblGrid>
          <a:tr h="600000">
            <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                <a:p><a:r><a:rPr lang="en-US"/><a:t>Quarter</a:t></a:r></a:p></a:txBody>
              <a:tcPr anchor="ctr"><a:solidFill><a:srgbClr val="4472C4"/></a:solidFill></a:tcPr></a:tc>
            <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                <a:p><a:r><a:rPr lang="en-US"/><a:t>Revenue</a:t></a:r></a:p></a:txBody>
              <a:tcPr anchor="ctr"/></a:tc>
          </a:tr>
          <a:tr h="400000">
            <a:tc gridSpan="2"><a:txBody><a:bodyPr/><a:lstStyle/>
                <a:p><a:r><a:rPr lang="en-US"/><a:t>Merged</a:t></a:r></a:p></a:txBody>
              <a:tcPr anchor="ctr"><a:lnB w="25400"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:lnB></a:tcPr></a:tc>
            <a:tc hMerge="1"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>
          </a:tr>
        </a:tbl>
      </a:graphicData></a:graphic>
    </p:graphicFrame>"#;

    fn read(xml: &str) -> (Option<ComposedItem>, ParseCtx) {
        let mut reader = XmlReader::from_str(xml);
        reader.read_event().expect("start");
        let mut ctx = ParseCtx::default();
        let mut resolve = |_: crate::slide::PartRequest<'_>| Err("unused".to_owned());
        let item = read_frame(&mut reader, &mut ctx, &mut resolve).expect("read");
        (item, ctx)
    }

    #[test]
    fn a_frame_with_a_table_becomes_a_composed_table() {
        let (item, mut ctx) = read(FRAME);
        ctx.finish();
        let Some(ComposedItem::Table(table)) = item else {
            panic!("expected a table, got {item:?}");
        };
        let inner = &table.table;
        assert_eq!(inner.columns.len(), 2);
        assert_eq!(inner.rows.len(), 2);
        assert_eq!(inner.header_rows, 1);
        assert_eq!(inner.rows[0].cells.len(), 2);
        // The merged-away cell is dropped, and the first one spans two columns.
        assert_eq!(inner.rows[1].cells.len(), 1);
        assert_eq!(inner.rows[1].cells[0].span, 2);
        // The header cell kept its fill and its anchor.
        assert_eq!(
            inner.rows[0].cells[0].shading,
            Some(Rgba::new(0x44, 0x72, 0xC4, 255))
        );
        assert_eq!(inner.rows[0].cells[0].vertical_align, VerticalAlign::Center);
        // The bottom border was read and the style sheet was replaced by a grid.
        assert!(inner.rows[1].cells[0].borders.bottom.is_some());
        assert!(inner.borders.outer.is_some());
        assert_eq!(ctx.table_styles_ignored, 1);
        // Text landed in the cell.
        assert_eq!(inner.rows[0].cells[1].blocks.len(), 1);
        // The frame offset became the table transform.
        assert!(
            (table.transform.e - 25.4).abs() < 1e-6,
            "{:?}",
            table.transform
        );
        assert!(
            (table.transform.f - 50.0).abs() < 1e-6,
            "{:?}",
            table.transform
        );
    }

    #[test]
    fn an_unknown_style_with_theme_accent_uses_the_decorated_fallback() {
        let (item, _) = read(FRAME);
        let Some(ComposedItem::Table(mut table)) = item else {
            panic!("expected a table");
        };
        let mut ctx = ParseCtx::default();
        apply_table_style(
            &mut table.table,
            Some("{00000000-0000-0000-0000-000000000000}"),
            TableFlags {
                first_row: true,
                band_row: false,
            },
            Some(Rgba::new(0x12, 0x34, 0x56, 255)),
            &mut ctx,
        );
        assert_eq!(ctx.table_styles_ignored, 1);
        assert_eq!(
            table.table.rows[0].cells[1].shading,
            Some(Rgba::new(0x12, 0x34, 0x56, 255))
        );
        assert!(table.table.borders.outer.is_some());
    }
}
