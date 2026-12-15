//! `p:graphicFrame` tables.
//!
//! A table is a frame (`p:xfrm` places it) around `a:tbl`: a grid of column
//! widths, rows with a declared height, and cells that carry their own text,
//! fill, borders and merges. The cell text is ordinary PresentationML text, so it
//! goes through the same reader as a shape's body and becomes Flow IR blocks;
//! the composed table then rides on the Flow IR table so the page engine can
//! typeset it.

use ofdbox_folio_ir::flow::{
    Border, BorderStyle, Cell, Column, ColumnWidth, Margins, Row, RowHeightRule,
    Table, TableBorders, TableWidth, VMerge, VerticalAlign,
};
use ofdbox_folio_ir::{ComposedItem, ComposedTable, Matrix, Rgba, Twips};
use quick_xml::events::Event;

use crate::presentation::emu_to_mm;
use crate::shape::ParseCtx;
use crate::xml::{attr, attr_u64, read_text, skip_element, xml_error, XmlReader};
use crate::PptxError;

/// Read a graphic frame; a table becomes a composed table and any other frame
/// (a chart, a diagram) is counted and skipped.
pub(crate) fn read_frame(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<Option<ComposedItem>, PptxError> {
    let mut offset = None;
    let mut table = None;
    // `a:graphic` and `a:graphicData` are the only children this descends into,
    // so a depth counter is enough to know which end tag closes the frame.
    let mut depth = 0_usize;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "graphic" | "graphicData" => depth += 1,
                "xfrm" => {
                    let xfrm = crate::shape::parse_xfrm(reader, &element, true)?;
                    offset = Some(xfrm.offset);
                }
                "tbl" => table = Some(parse_table(reader, ctx)?),
                "chart" | "diagram" | "relIds" => {
                    ctx.skipped_frames += 1;
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            Event::Empty(element) => match element.local_name().as_ref() {
                "chart" | "diagram" | "relIds" => ctx.skipped_frames += 1,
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
    let Some(table) = table else {
        return Ok(None);
    };
    let mut composed = ComposedTable::new(table);
    if let Some(offset) = offset {
        composed.transform = Matrix::translate(offset.x, offset.y);
    }
    Ok(Some(ComposedItem::Table(composed)))
}

fn parse_table(reader: &mut XmlReader<'_>, ctx: &mut ParseCtx) -> Result<Table, PptxError> {
    let mut columns: Vec<Column> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut header_rows = 0_u32;
    let mut style_id = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(element) => match element.local_name().as_ref() {
                "tblPr" => {
                    if on(attr(&element, "firstRow").as_deref().unwrap_or_default()) {
                        header_rows = 1;
                    }
                    style_id = parse_table_properties(reader)?;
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
    let mut borders = TableBorders::default();
    if style_id.is_some() {
        // The table style sheet is not applied yet. Draw a plain grid so the
        // table stays readable, and say so.
        let line = Border {
            width: Twips::from_pt(0.5),
            color: Rgba::new(0xA6, 0xA6, 0xA6, 255),
            style: BorderStyle::Solid,
        };
        borders = TableBorders {
            outer: Some(line),
            horizontal: Some(line),
            vertical: Some(line),
        };
        ctx.table_styles_ignored += 1;
    }
    Ok(Table {
        columns,
        rows,
        header_rows,
        borders,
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
    })
}

/// PowerPoint's default cell padding: 0.1 in sideways, 0.05 in vertically.
fn cell_padding_x() -> Twips {
    Twips::from_mm(2.54)
}

fn cell_padding_y() -> Twips {
    Twips::from_mm(1.27)
}

/// Read `a:tblPr`, returning the table style id when it names one.
fn parse_table_properties(reader: &mut XmlReader<'_>) -> Result<Option<String>, PptxError> {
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
            Event::End(_) => break,
            Event::Eof => {
                return Err(PptxError::Structure("a:tblPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok(style_id)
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
        let item = read_frame(&mut reader, &mut ctx).expect("read");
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
        assert_eq!(inner.rows[0].cells[0].shading, Some(Rgba::new(0x44, 0x72, 0xC4, 255)));
        assert_eq!(inner.rows[0].cells[0].vertical_align, VerticalAlign::Center);
        // The bottom border was read and the style sheet was replaced by a grid.
        assert!(inner.rows[1].cells[0].borders.bottom.is_some());
        assert!(inner.borders.outer.is_some());
        assert_eq!(ctx.table_styles_ignored, 1);
        // Text landed in the cell.
        assert_eq!(inner.rows[0].cells[1].blocks.len(), 1);
        // The frame offset became the table transform.
        assert!((table.transform.e - 25.4).abs() < 1e-6, "{:?}", table.transform);
        assert!((table.transform.f - 50.0).abs() < 1e-6, "{:?}", table.transform);
    }
}