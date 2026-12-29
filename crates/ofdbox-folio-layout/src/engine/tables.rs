//! tables layout.

use std::ops::Range;

use super::scripts;
use super::*;

/// Per-cell bookkeeping for vertical alignment.
struct CellAlignMetrics {
    scene: Range<usize>,
    items: Range<usize>,
    lines: Range<usize>,
    content_top: f64,
    content_bottom: f64,
    padding_top: f64,
    padding_bottom: f64,
    align: VerticalAlign,
    left: f64,
    width: f64,
    shading: Option<Rgba>,
}

impl<'a> Engine<'a> {
    // ---- Tables ----

    pub(crate) fn place_table(&mut self, table: &Table) {
        if table.rows.is_empty() || table.columns.is_empty() {
            self.warn("table has no rows or columns; skipped");
            return;
        }
        let nested = self.in_frame;
        let pages_before = self.fixed.pages.len();
        let content_width = self.content_width();
        let (target_width, scale_fixed) = match table.width {
            ofdbox_folio_ir::TableWidth::Twips(width) => (width.to_mm().max(1.0), true),
            ofdbox_folio_ir::TableWidth::Percent(percent) => {
                (content_width * percent.clamp(0.0, 100.0) / 100.0, true)
            }
            _ => (content_width, false),
        };
        let widths = self.table_widths(table, target_width, scale_fixed);
        let (row_baselines, min_heights) = self.table_row_min_heights(table, &widths);
        let row_heights: Vec<f64> = row_baselines
            .iter()
            .zip(&min_heights)
            .map(|(baseline, extra)| baseline + extra)
            .collect();
        let table_width: f64 = widths.iter().sum();
        let indent = table.indent.to_mm();
        let offset = match table.alignment {
            Align::Center => (content_width - table_width) / 2.0 + indent,
            Align::Right => content_width - table_width - indent,
            _ => indent,
        };
        let table_left = self.frame.left + offset;
        let header_rows = usize::try_from(table.header_rows)
            .unwrap_or(0)
            .min(table.rows.len());
        // Tables inside a frame (headers, footers, cells) must not trigger page
        // breaks: doing so while laying out a header would recursively rebuild
        // the page header forever. Let a too-tall row overflow its frame instead.
        let page_bottom = if nested { 1.0e9 } else { self.bottom() };
        let mut index = 0_usize;
        // Continuation position for in-row splitting: `Some` means this row has
        // not been fully laid out yet.
        let mut resume: Option<Vec<Option<CellContinuation>>> = None;
        let mut guard = 0_usize;
        while index < table.rows.len() {
            guard += 1;
            if guard > table.rows.len() * 8 + 16 {
                self.warn("abnormal table pagination count; stopped laying out this table");
                break;
            }
            let snapshot = self.snapshot();
            let top = self.cursor;
            let fragment = self.layout_row(
                table,
                &widths,
                index,
                top,
                page_bottom,
                resume.as_deref(),
                false,
                true,
                table_left,
                min_heights[index],
                &row_heights,
            );
            let complete = fragment.continuation.iter().all(Option::is_none);
            if complete && fragment.bottom <= page_bottom + 1e-6 {
                // The whole row fits on this page.
                self.cursor = fragment.bottom;
                index += 1;
                resume = None;
                continue;
            }
            if table.rows[index].cant_split && !complete && top > self.page_frame().top + 1e-6 {
                // The row must stay on one page: move it as a whole and retry.
                self.restore(snapshot);
                self.new_flow();
                self.repeat_header_rows(
                    table,
                    &widths,
                    header_rows,
                    page_bottom,
                    table_left,
                    &min_heights,
                    &row_heights,
                );
                let retry = self.layout_row(
                    table,
                    &widths,
                    index,
                    self.cursor,
                    page_bottom,
                    None,
                    true,
                    true,
                    table_left,
                    min_heights[index],
                    &row_heights,
                );
                if retry.continuation.iter().any(Option::is_some) {
                    self.diagnostic(
                        DiagnosticCode::Geometry,
                        "row cannot be split and is taller than the page; allowed to overflow",
                    );
                }
                self.cursor = retry.bottom;
                index += 1;
                resume = None;
                continue;
            }
            if !fragment.placed_any {
                // Not a single line was placed: move the whole row to the next
                // page, repeat the header and try again.
                self.restore(snapshot);
                self.new_flow();
                self.repeat_header_rows(
                    table,
                    &widths,
                    header_rows,
                    page_bottom,
                    table_left,
                    &min_heights,
                    &row_heights,
                );
                let retry = self.layout_row(
                    table,
                    &widths,
                    index,
                    self.cursor,
                    page_bottom,
                    None,
                    true,
                    true,
                    table_left,
                    min_heights[index],
                    &row_heights,
                );
                if retry.bottom > page_bottom + 1e-6 {
                    self.diagnostic(
                        DiagnosticCode::Geometry,
                        "table row is taller than the available height; split by row or allowed to overflow",
                    );
                }
                self.cursor = retry.bottom;
                index += 1;
                resume = None;
                continue;
            }
            // In-row splitting: keep the part laid out on this page and continue
            // the rest on the next page.
            self.cursor = fragment.bottom;
            self.new_flow();
            self.repeat_header_rows(
                table,
                &widths,
                header_rows,
                page_bottom,
                table_left,
                &min_heights,
                &row_heights,
            );
            if complete {
                // Only padding / fixed row height overflows; the row itself is
                // already complete.
                index += 1;
                resume = None;
            } else {
                if row_has_floating(&table.rows[index]) && !self.float_row_split_reported {
                    self.diagnostic(
                        DiagnosticCode::Geometry,
                        "table row with floating objects spans pages; continuation is approximate",
                    );
                    self.float_row_split_reported = true;
                }
                self.diagnostic(
                    DiagnosticCode::Geometry,
                    "table row spans pages; continued by row",
                );
                resume = Some(fragment.continuation);
            }
        }
        if nested && self.fixed.pages.len() > pages_before && !self.nested_table_split_reported {
            self.diagnostic(
                DiagnosticCode::Geometry,
                "nested table spans pages; continuation is approximate",
            );
            self.nested_table_split_reported = true;
        }
    }

    /// Repeat the header rows when the table crosses a page.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn repeat_header_rows(
        &mut self,
        table: &Table,
        widths: &[f64],
        count: usize,
        limit: f64,
        table_left: f64,
        min_heights: &[f64],
        row_heights: &[f64],
    ) {
        for header in 0..count {
            let fragment = self.layout_row(
                table,
                widths,
                header,
                self.cursor,
                limit,
                None,
                true,
                false,
                table_left,
                min_heights.get(header).copied().unwrap_or(1.0),
                row_heights,
            );
            self.cursor = fragment.bottom;
        }
    }

    /// Table column widths (millimeters), scaled to `target_width`.
    pub(crate) fn table_widths(
        &mut self,
        table: &Table,
        target_width: f64,
        scale_fixed: bool,
    ) -> Vec<f64> {
        let total = target_width.max(1.0);
        if table.autofit
            && let Some(widths) = self.autofit_widths(table, total)
        {
            return widths;
        }
        let mut widths = vec![0.0_f64; table.columns.len()];
        let mut fixed = 0.0;
        let mut weights = 0_u32;
        for (index, column) in table.columns.iter().enumerate() {
            match column.width {
                ColumnWidth::Twips(twips) => {
                    let width = twips.to_mm().max(0.0);
                    widths[index] = width;
                    fixed += width;
                }
                ColumnWidth::Weight(weight) => weights += u32::from(weight.max(1)),
                _ => weights += 1,
            }
        }
        if weights > 0 {
            let remaining = (total - fixed).max(0.0);
            for (index, column) in table.columns.iter().enumerate() {
                let weight = match column.width {
                    ColumnWidth::Weight(weight) => u32::from(weight.max(1)),
                    ColumnWidth::Twips(_) => 0,
                    _ => 1,
                };
                if weight > 0 {
                    widths[index] = remaining * f64::from(weight) / f64::from(weights);
                }
            }
        } else if fixed > 0.0 && (scale_fixed || fixed > total) {
            let scale = total / fixed;
            for width in &mut widths {
                *width *= scale;
            }
        }
        widths
    }

    /// Content-derived column widths for autofit tables.
    ///
    /// Fixed columns keep their declared width; weighted columns are sized from their
    /// widest single-span cell content.
    fn autofit_widths(&mut self, table: &Table, target: f64) -> Option<Vec<f64>> {
        let mut desired = vec![0.0_f64; table.columns.len()];
        for (index, column) in table.columns.iter().enumerate() {
            if let ColumnWidth::Twips(width) = column.width {
                desired[index] = width.to_mm().max(0.0);
            }
        }
        for row in &table.rows {
            let mut column = 0_usize;
            for cell in &row.cells {
                let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
                if span == 1
                    && column < desired.len()
                    && !matches!(table.columns[column].width, ColumnWidth::Twips(_))
                {
                    let padding = cell.padding.unwrap_or(table.cell_padding);
                    let mut width = 0.0_f64;
                    for block in &cell.blocks {
                        width = width.max(self.intrinsic_block_width(block));
                    }
                    let width =
                        width + padding.left.to_mm().max(0.0) + padding.right.to_mm().max(0.0);
                    desired[column] = desired[column].max(width);
                }
                column += span;
            }
        }
        // A spanning cell can be wider than the single-span columns under it. Widen
        // the flexible columns in its span so the entry fits, just as TeX distributes
        // a multicolumn's natural width over its columns.
        for row in &table.rows {
            let mut column = 0_usize;
            for cell in &row.cells {
                let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
                if span > 1 && column + span <= desired.len() {
                    let padding = cell.padding.unwrap_or(table.cell_padding);
                    let mut width = 0.0_f64;
                    for block in &cell.blocks {
                        width = width.max(self.intrinsic_block_width(block));
                    }
                    let required =
                        width + padding.left.to_mm().max(0.0) + padding.right.to_mm().max(0.0);
                    let current: f64 = desired[column..column + span].iter().sum();
                    if required > current {
                        let flexible: Vec<usize> = (column..column + span)
                            .filter(|index| {
                                !matches!(table.columns[*index].width, ColumnWidth::Twips(_))
                            })
                            .collect();
                        if !flexible.is_empty() {
                            let extra = (required - current) / flexible.len() as f64;
                            for index in flexible {
                                desired[index] += extra;
                            }
                        }
                    }
                }
                column += span;
            }
        }
        if desired.iter().all(|width| *width <= 0.0) {
            return None;
        }
        let total: f64 = desired.iter().sum();
        let scale = if total > 0.0
            && (total > target || !matches!(table.width, ofdbox_folio_ir::TableWidth::Auto))
        {
            target / total
        } else {
            1.0
        };
        for width in &mut desired {
            *width = (*width * scale).max(1.0);
        }
        Some(desired)
    }

    /// Natural width of a block when it is not wrapped.
    fn intrinsic_block_width(&mut self, block: &Block) -> f64 {
        match block {
            Block::Paragraph(paragraph) => {
                let laid = self.lay_out_paragraph(paragraph, self.total_pages);
                let mut width = 0.0_f64;
                for line in &laid.lines {
                    let line_width: f64 = laid.pieces[line.start..line.end]
                        .iter()
                        .map(|piece| piece.width)
                        .sum();
                    width = width.max(line_width);
                }
                width
                    + laid.style.left_indent.to_mm().max(0.0)
                    + laid.style.right_indent.to_mm().max(0.0)
            }
            Block::Image(image) => image.size.map(|(width, _)| width.to_mm()).unwrap_or(0.0),
            Block::Row(row) => {
                let cells: f64 = row.cells.iter().map(|cell| cell.width.to_mm()).sum();
                cells + row.gap.to_mm() * row.cells.len().saturating_sub(1) as f64
            }
            Block::Columns(columns) => columns
                .blocks
                .iter()
                .map(|block| self.intrinsic_block_width(block))
                .fold(0.0_f64, f64::max),
            _ => 0.0,
        }
    }

    /// Per-row content baselines and the extra height added to rows covered by a
    /// vertical merge.
    fn table_row_min_heights(&mut self, table: &Table, widths: &[f64]) -> (Vec<f64>, Vec<f64>) {
        let mut heights = vec![0.0_f64; table.rows.len()];
        let mut baseline = vec![0.0_f64; table.rows.len()];
        for (row_index, row) in table.rows.iter().enumerate() {
            let mut column = 0_usize;
            let mut content = 0.0_f64;
            for cell in &row.cells {
                let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
                let width: f64 = widths.iter().skip(column).take(span).sum();
                if width > 0.0 && cell.v_merge != ofdbox_folio_ir::VMerge::Continue {
                    content = content.max(self.measure_cell_height(cell, width, table));
                }
                column += span;
            }
            baseline[row_index] = match row.height {
                Some(fixed) => match row.height_rule {
                    ofdbox_folio_ir::RowHeightRule::Auto => content,
                    ofdbox_folio_ir::RowHeightRule::Exact => fixed.to_mm().max(1.0),
                    _ => content.max(fixed.to_mm().max(1.0)),
                },
                None => content,
            }
            .max(1.0);
        }
        let max_row_height = (self.bottom() - self.frame.top).max(1.0);
        // Stretch rows that a vertical-merge start cell spans so its content fits.
        for row_index in 0..table.rows.len() {
            let mut column = 0_usize;
            for cell in &table.rows[row_index].cells {
                let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
                let width: f64 = widths.iter().skip(column).take(span).sum();
                if width > 0.0 && cell.v_merge == ofdbox_folio_ir::VMerge::Restart {
                    let required = self.measure_cell_height(cell, width, table);
                    let mut end = row_index + 1;
                    while end < table.rows.len()
                        && cell_at_column(&table.rows[end], column)
                            .is_some_and(|next| next.v_merge == ofdbox_folio_ir::VMerge::Continue)
                    {
                        end += 1;
                    }
                    let exact = table.rows[row_index..end].iter().any(|row| {
                        matches!(row.height_rule, ofdbox_folio_ir::RowHeightRule::Exact)
                    });
                    if !exact
                        && end > row_index
                        && required <= max_row_height
                        && required > baseline[row_index..end].iter().sum::<f64>()
                    {
                        let current: f64 = baseline[row_index..end]
                            .iter()
                            .zip(&heights[row_index..end])
                            .map(|(base, extra)| base + extra)
                            .sum();
                        if required > current {
                            let extra = (required - current) / (end - row_index) as f64;
                            for height in &mut heights[row_index..end] {
                                *height += extra;
                            }
                        }
                    }
                }
                column += span;
            }
        }
        (baseline, heights)
    }

    /// Content height of one cell at the given cell width.
    fn measure_cell_height(
        &mut self,
        cell: &ofdbox_folio_ir::Cell,
        width: f64,
        table: &Table,
    ) -> f64 {
        let padding = cell.padding.unwrap_or(table.cell_padding);
        let inner =
            (width - padding.left.to_mm().max(0.0) - padding.right.to_mm().max(0.0)).max(1.0);
        self.measure_blocks(&cell.blocks, inner)
            + padding.top.to_mm().max(0.0)
            + padding.bottom.to_mm().max(0.0)
    }

    /// Lay out one row (possibly only part of it) and return the bottom occupied
    /// on this page plus the continuation position of each cell.
    ///
    /// `limit` is the available bottom boundary on this page: cell content stops
    /// at the boundary and the remainder is handed to the next page through
    /// `CellContinuation`. `resume` is the continuation position this row left on
    /// the previous page, and `force` means one line must be laid out even if
    /// nothing fits (to prevent an infinite loop).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_row(
        &mut self,
        table: &Table,
        widths: &[f64],
        index: usize,
        top: f64,
        limit: f64,
        resume: Option<&[Option<CellContinuation>]>,
        force: bool,
        allow_floating: bool,
        table_left: f64,
        min_height: f64,
        row_heights: &[f64],
    ) -> RowFragment {
        let row: &Row = &table.rows[index];
        let saved_frame = self.frame;
        let saved_cursor = self.cursor;
        let saved_in_frame = self.in_frame;
        self.in_frame = true;

        let mut x = table_left;
        let mut max_bottom = top;
        let mut placed_any = false;
        let mut continuation = vec![None; row.cells.len()];
        let mut align_metrics: Vec<CellAlignMetrics> = Vec::new();
        // Column cursor: a merged cell occupies several columns according to its
        // span.
        let mut column = 0_usize;
        for (cell_index, cell) in row.cells.iter().enumerate() {
            let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
            let width: f64 = widths.iter().skip(column).take(span).sum();
            if width <= 0.0 {
                column += span;
                continue;
            }
            let padding = cell.padding.unwrap_or(table.cell_padding);
            let padding_top = padding.top.to_mm().max(0.0);
            let padding_bottom = padding.bottom.to_mm().max(0.0);
            let padding_left = padding.left.to_mm().max(0.0);
            let padding_right = padding.right.to_mm().max(0.0);
            let inner_left = x + padding_left;
            let inner_width = (width - padding_left - padding_right).max(1.0);
            let scene_start = self.page.scene.children.len();
            let items_start = self.page.items.len();
            let lines_start = self.page.lines.len();
            let resume_at = resume.and_then(|items| items.get(cell_index).copied().flatten());
            // A vertically merged continuation cell has no content of its own; it
            // is covered by the starting cell above.
            if cell.v_merge == ofdbox_folio_ir::VMerge::Continue {
                x += width;
                column += span;
                continue;
            }
            // Vertically merged cells are anchored in their first row. Center or
            // bottom-align them against the combined height of the rows they span
            // so they sit where the merge indicates instead of at the row top.
            let mut content_offset = 0.0_f64;
            let mut align = cell.vertical_align;
            if cell.v_merge == ofdbox_folio_ir::VMerge::Restart
                && cell.vertical_align != VerticalAlign::Top
                && resume.is_none()
            {
                let end = vertical_merge_end(table, index, column);
                if end > index + 1 {
                    let target: f64 = row_heights
                        .get(index..end)
                        .map(|heights| heights.iter().sum())
                        .unwrap_or(0.0);
                    if target > 0.0 && top + target <= limit + 1e-6 {
                        let content_height = self.measure_cell_height(cell, width, table);
                        let offset = match cell.vertical_align {
                            VerticalAlign::Center => (target - content_height) / 2.0,
                            VerticalAlign::Bottom => target - content_height,
                            _ => 0.0,
                        };
                        if offset > 0.01 {
                            content_offset = offset;
                            align = VerticalAlign::Top;
                        }
                    }
                }
            }
            let content_top = top + padding_top + content_offset;
            let outcome = self.layout_cell(
                cell,
                Frame {
                    left: inner_left,
                    width: inner_width,
                    top: content_top,
                    bottom: limit,
                },
                content_top,
                resume_at,
                force,
                allow_floating,
            );
            align_metrics.push(CellAlignMetrics {
                scene: scene_start..self.page.scene.children.len(),
                items: items_start..self.page.items.len(),
                lines: lines_start..self.page.lines.len(),
                content_top,
                content_bottom: outcome.bottom,
                padding_top,
                padding_bottom,
                align,
                left: x,
                width,
                shading: cell.shading.clone(),
            });
            placed_any |= outcome.placed_any;
            max_bottom = max_bottom.max(outcome.bottom + padding_bottom - content_offset);
            continuation[cell_index] = outcome.continuation;
            x += width;
            column += span;
        }

        self.frame = saved_frame;
        self.cursor = saved_cursor;
        self.in_frame = saved_in_frame;

        let complete = continuation.iter().all(Option::is_none);
        let mut height = (max_bottom - top).max(1.0);
        if complete && let Some(fixed) = row.height {
            let fixed = fixed.to_mm().max(1.0);
            height = match row.height_rule {
                ofdbox_folio_ir::RowHeightRule::Auto => height,
                ofdbox_folio_ir::RowHeightRule::AtLeast => height.max(fixed),
                ofdbox_folio_ir::RowHeightRule::Exact => fixed,
                _ => height.max(fixed),
            };
        }
        if !matches!(row.height_rule, ofdbox_folio_ir::RowHeightRule::Exact) {
            height = height.max(min_height);
        }
        if complete {
            for metric in &align_metrics {
                let content = (metric.content_bottom - metric.content_top).max(0.0);
                let available = (height - metric.padding_top - metric.padding_bottom).max(0.0);
                let delta = match metric.align {
                    VerticalAlign::Center => (available - content) / 2.0,
                    VerticalAlign::Bottom => available - content,
                    _ => 0.0,
                };
                if delta > 0.01 {
                    self.shift_region_y(&metric.scene, &metric.items, &metric.lines, delta);
                }
            }
        }
        // Cell backgrounds go behind the cell content; insert from the end so
        // earlier scene indices remain valid.
        for metric in align_metrics.iter().rev() {
            if let Some(color) = metric.shading.clone() {
                self.insert_cell_shading(
                    metric.scene.start,
                    metric.left,
                    top,
                    metric.width,
                    height,
                    color,
                );
            }
        }
        if placed_any {
            self.draw_row_borders(table, widths, index, top, top + height, table_left);
        }
        RowFragment {
            bottom: top + height,
            continuation,
            placed_any,
        }
    }

    /// Lay out inside a cell's sub-frame, up to `frame.bottom` at most.
    pub(crate) fn layout_cell(
        &mut self,
        cell: &ofdbox_folio_ir::Cell,
        frame: Frame,
        top: f64,
        resume: Option<CellContinuation>,
        force: bool,
        allow_floating: bool,
    ) -> CellOutcome {
        let saved_frame = self.frame;
        let saved_cursor = self.cursor;
        let saved_in_frame = self.in_frame;
        let saved_exclusions = std::mem::take(&mut self.frame_exclusions);
        let saved_element_start = self.frame_element_start;
        let saved_float_bottom = self.frame_float_bottom;
        self.frame = frame;
        self.cursor = top;
        self.in_frame = true;
        self.frame_element_start = self.page.scene.children.len();
        self.frame_float_bottom = top;

        if allow_floating && resume.is_none() {
            for block in &cell.blocks {
                if let Block::Floating(floating) = block {
                    self.place_floating_in_frame(floating);
                }
            }
        }

        let mut block_index = resume.map(|item| item.block).unwrap_or(0);
        let mut line = resume.map(|item| item.line).unwrap_or(0);
        let mut placed_any = false;
        let mut continuation = None;
        while block_index < cell.blocks.len() {
            match &cell.blocks[block_index] {
                Block::Floating(_) => {
                    block_index += 1;
                    line = 0;
                }
                Block::Paragraph(paragraph) => {
                    // Only the first continued block needs `force`; later blocks
                    // are left for the next page when they do not fit.
                    let force_this = force && block_index == resume.map_or(0, |item| item.block);
                    let wrapped = !self.frame_exclusions.is_empty()
                        || resume.is_some_and(|item| item.wrapped);
                    if wrapped {
                        let (next, total, placed) = self.place_paragraph_bounded_wrapped(
                            paragraph,
                            line,
                            frame.bottom,
                            force_this,
                        );
                        placed_any |= placed;
                        if next < total {
                            continuation = Some(CellContinuation {
                                block: block_index,
                                line: next,
                                wrapped: true,
                            });
                            break;
                        }
                        block_index += 1;
                        line = 0;
                    } else {
                        let (next, total) =
                            self.place_paragraph_bounded(paragraph, line, frame.bottom, force_this);
                        placed_any |= next > line;
                        if next < total {
                            continuation = Some(CellContinuation {
                                block: block_index,
                                line: next,
                                wrapped: false,
                            });
                            break;
                        }
                        block_index += 1;
                        line = 0;
                    }
                }
                block => {
                    if self.cursor > frame.bottom + 1e-6 && placed_any {
                        continuation = Some(CellContinuation {
                            block: block_index,
                            line: 0,
                            wrapped: false,
                        });
                        break;
                    }
                    let before = self.cursor;
                    self.place_block(block);
                    placed_any |= self.cursor > before || matches!(block, Block::Paragraph(_));
                    block_index += 1;
                    line = 0;
                }
            }
        }

        // A cell ends the paragraph flow: the spacing owed by its last paragraph belongs to no
        // following paragraph inside the row, and counting it made every row taller than Word
        // draws it.
        self.pending_space_after = 0.0;
        let bottom = self.cursor.max(self.frame_float_bottom);
        self.frame = saved_frame;
        self.cursor = saved_cursor;
        self.in_frame = saved_in_frame;
        self.frame_exclusions = saved_exclusions;
        self.frame_element_start = saved_element_start;
        self.frame_float_bottom = saved_float_bottom;
        CellOutcome {
            bottom,
            continuation,
            placed_any,
        }
    }

    /// Draw the border of every cell in a row.
    pub(crate) fn draw_row_borders(
        &mut self,
        table: &Table,
        widths: &[f64],
        index: usize,
        top: f64,
        bottom: f64,
        table_left: f64,
    ) {
        let rows = table.rows.len();
        let columns = widths.len();
        let left = table_left;
        let mut x = left;
        let mut column = 0_usize;
        for cell in &table.rows[index].cells {
            let span = usize::try_from(cell.span.max(1)).unwrap_or(1);
            let width: f64 = widths.iter().skip(column).take(span).sum();
            if width <= 0.0 {
                column += span;
                continue;
            }
            let is_first_row = index == 0;
            let is_last_row = index + 1 == rows;
            let is_first_column = column == 0;
            let is_last_column = column + span >= columns;
            let horizontal = if is_first_row || is_last_row {
                table
                    .borders
                    .outer
                    .as_ref()
                    .or(table.borders.horizontal.as_ref())
                    .cloned()
            } else {
                table
                    .borders
                    .horizontal
                    .as_ref()
                    .or(table.borders.outer.as_ref())
                    .cloned()
            };
            let vertical = if is_first_column || is_last_column {
                table
                    .borders
                    .outer
                    .as_ref()
                    .or(table.borders.vertical.as_ref())
                    .cloned()
            } else {
                table
                    .borders
                    .vertical
                    .as_ref()
                    .or(table.borders.outer.as_ref())
                    .cloned()
            };
            if let Some(border) = cell.borders.top.as_ref().or(horizontal.as_ref()).cloned() {
                // The top of a vertically merged continuation cell is covered by
                // the cell above, so no line is drawn there.
                if cell.v_merge != ofdbox_folio_ir::VMerge::Continue {
                    self.line(Point::new(x, top), Point::new(x + width, top), border);
                }
            }
            if let Some(border) = cell
                .borders
                .bottom
                .as_ref()
                .or(horizontal.as_ref())
                .cloned()
            {
                self.line(Point::new(x, bottom), Point::new(x + width, bottom), border);
            }
            if let Some(border) = cell.borders.left.as_ref().or(vertical.as_ref()).cloned() {
                self.line(Point::new(x, top), Point::new(x, bottom), border);
            }
            if let Some(border) = cell.borders.right.as_ref().or(vertical.as_ref()).cloned() {
                self.line(
                    Point::new(x + width, top),
                    Point::new(x + width, bottom),
                    border,
                );
            }
            x += width;
            column += span;
        }
    }

    /// Shift the scene elements and text items emitted by one cell vertically.
    pub(crate) fn shift_region_y(
        &mut self,
        scene: &Range<usize>,
        items: &Range<usize>,
        lines: &Range<usize>,
        dy: f64,
    ) {
        for element in &mut self.page.scene.children[scene.clone()] {
            shift_element_y(element, dy);
        }
        for item in &mut self.page.items[items.clone()] {
            item.transform.f += dy;
            item.bbox.y += dy;
        }
        for line in &mut self.page.lines[lines.clone()] {
            line.bbox.y += dy;
            line.baseline += dy;
        }
    }

    /// Insert a filled rectangle behind one cell's content.
    pub(crate) fn insert_cell_shading(
        &mut self,
        scene_index: usize,
        left: f64,
        top: f64,
        width: f64,
        height: f64,
        color: Rgba,
    ) {
        let mut path = Path::new();
        path.move_to(Point::new(left, top));
        path.line_to(Point::new(left + width, top));
        path.line_to(Point::new(left + width, top + height));
        path.line_to(Point::new(left, top + height));
        path.close();
        let element = Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(color)),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let index = scene_index.min(self.page.scene.children.len());
        self.page.scene.children.insert(index, element);
    }

    /// Draw one table border line.
    pub(crate) fn line(&mut self, from: Point, to: Point, border: Border) {
        if border.width.to_mm() <= 0.0 {
            return;
        }
        let mut path = Path::new();
        path.move_to(from);
        path.line_to(to);
        self.page.scene.children.push(Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: None,
            stroke: Some(StrokePaint {
                paint: Paint::Color(border.color),
                style: StrokeStyle {
                    width: border.width.to_mm().max(0.05),
                    cap: LineCap::Butt,
                    join: LineJoin::Miter,
                    ..StrokeStyle::default()
                },
            }),
            rule: FillRule::NonZero,
        }));
    }

    /// Space before a paragraph. Word collapses the space after the previous paragraph and the
    /// space before this one into the larger of the two, and drops both at the top of a page.
    /// Spacing in front of a paragraph: none between paragraphs that ask for contextual
    /// spacing and follow one that did the same (`w:contextualSpacing`).
    pub(crate) fn begin_paragraph_spacing(&mut self, style: &ParaStyle) {
        if style.contextual_spacing && self.last_contextual {
            self.pending_space_after = 0.0;
        } else {
            self.advance_space(style.space_before);
        }
        self.last_contextual = style.contextual_spacing;
    }
    pub(crate) fn advance_space(&mut self, space: Twips) {
        let gap = if self.options.additive_paragraph_spacing {
            self.pending_space_after + space.to_mm().max(0.0)
        } else {
            self.pending_space_after.max(space.to_mm().max(0.0))
        };
        self.pending_space_after = 0.0;
        if gap <= 0.0 {
            return;
        }
        if self.cursor <= self.margins.top + 1e-6 {
            return;
        }
        // Space before the first paragraph of a table cell (or another text
        // frame) is dropped, as Word and PowerPoint do at the top of a frame.
        if self.in_frame && self.cursor <= self.frame.top + 1e-6 {
            return;
        }
        self.cursor += gap;
    }

    /// Apply spacing owed by the paragraph just placed, before a block that is not a paragraph.
    pub(crate) fn flush_pending_space(&mut self) {
        let gap = std::mem::replace(&mut self.pending_space_after, 0.0);
        if gap > 0.0 && self.cursor > self.margins.top + 1e-6 {
            self.cursor += gap;
        }
    }

    pub(crate) fn place_paragraph(&mut self, paragraph: &Paragraph, total_pages: Option<usize>) {
        self.begin_paragraph_marks(paragraph);
        let laid = self.lay_out_paragraph(paragraph, total_pages);
        let LaidParagraph {
            style,
            pieces,
            links,
            images,
            lines,
            inset_left,
        } = laid;

        self.begin_paragraph_spacing(&style);

        if paragraph.heading_level.is_some() {
            let title = paragraph_text(paragraph);
            if !title.trim().is_empty() {
                let level = paragraph.heading_level.unwrap_or(1).max(1);
                let page = self.fixed.pages.len();
                self.headings.push((level, title, page, self.cursor));
            }
        }

        let line_count = lines.len();
        // An empty paragraph is still a line of text, with the space before and after it, as
        // Word lays it out.
        if lines.is_empty() {
            self.begin_paragraph_spacing(&style);
            self.apply_pending_page_marks();
            self.cursor += 12.0 * 25.4 / 72.0 * 1.2;
            self.advance_space(style.space_after);
            return;
        }

        // Square floating objects: paragraphs that vertically overlap the object
        // are re-laid out line by line (each line breaks against the width
        // available at that moment).
        if !self.in_frame && line_count > 0 {
            // Probe with a whole-paragraph height estimate: as soon as any part
            // falls in a wrap band, switch to the line-by-line path.
            let first_size = self.max_size(&pieces, &lines[0]);
            let estimate = line_count as f64 * (first_size * 1.2).max(1.0);
            let (probe_left, probe_right) =
                self.floating_insets(self.cursor, self.cursor + estimate);
            if probe_left > 0.0 || probe_right > 0.0 {
                // When the object covers almost the whole text width there is no
                // usable side band; move the paragraph below the object instead
                // of wrapping it one character per line.
                let available = self.content_width() - probe_left - probe_right;
                if available < 8.0 {
                    let mut below = self.cursor;
                    for exclusion in &self.float_exclusions {
                        if exclusion.bottom > below && exclusion.top < self.cursor + estimate {
                            below = below.max(exclusion.bottom);
                        }
                    }
                    self.cursor = below;
                } else {
                    self.place_paragraph_wrapped(&style, &pieces, &links, &images);
                    return;
                }
            }
        }

        // keep_lines_together: if the whole paragraph does not fit, move all of it
        // to the next column / page.
        if !self.in_frame && self.page_body && style.keep_lines_together && line_count > 0 {
            let block = Block::Paragraph(paragraph.clone());
            let total = self.measure_blocks(std::slice::from_ref(&block), self.content_width());
            let content = self.bottom() - self.frame.top;
            if total <= content && self.cursor + total > self.bottom() + 1e-6 {
                self.new_flow();
            }
        }

        let mut index = 0_usize;
        while index < line_count {
            // A paragraph that reaches a floating object after its first lines were placed at
            // full width - typically because it continued onto this page - finishes through
            // the line-by-line path, which asks for the width available at each line.
            if !self.in_frame {
                let box_height = self
                    .line_box(&style, &pieces, &images, &lines[index])
                    .height;
                let (left, right) = self.floating_insets(self.cursor, self.cursor + box_height);
                if left > 0.001 || right > 0.001 {
                    let start = lines[index].start;
                    self.place_paragraph_wrapped_from(
                        &style, &pieces, &links, &images, start, false,
                    );
                    return;
                }
            }
            // How many more lines still fit on this page.
            let fit = if self.in_frame {
                line_count - index
            } else {
                self.lines_that_fit(&style, &pieces, &images, &lines, index, self.bottom())
            };
            let at_top = self.cursor <= self.frame.top + 0.01;
            if fit == 0 && !self.in_frame && self.page_body {
                // Not even one line fits: move to the next column / page and
                // recompute. At the top of a page a new flow would never make
                // progress, so the line is placed overflowing instead.
                if !at_top {
                    self.new_flow();
                    continue;
                }
            }
            let mut take = fit.max(1);
            // Widow: only 1 line fits on this page while more content follows,
            // and this is not the top of the page → move the whole paragraph.
            if !self.in_frame && self.page_body && take == 1 && index + 1 < line_count && !at_top {
                self.new_flow();
                continue;
            }
            // Orphan: only 1 line would be left after the page break → place one
            // fewer line here so the next page gets at least two.
            if !self.in_frame && self.page_body && take >= 2 && index + take + 1 == line_count {
                take -= 1;
            }
            for offset in 0..take {
                let line = &lines[index + offset];
                // The line box height and baseline are both driven by the font
                // metrics; images stretch the line box by their height.
                let line_box = self.line_box(&style, &pieces, &images, line);
                let baseline = self.cursor + line_box.ascent;
                let first = index + offset == 0;
                let last = index + offset + 1 == line_count;
                if first {
                    self.apply_pending_page_marks();
                }
                self.emit_line(
                    &style, &pieces, line, first, last, baseline, &links, &images, inset_left,
                );
                self.cursor += line_box.height;
            }
            index += take;
            if index < line_count && !self.in_frame && self.page_body {
                self.new_flow();
            }
        }
        self.pending_space_after = style.space_after.to_mm().max(0.0);
    }

    /// Line-by-line wrapping: re-break each line against the width available at
    /// the current y, going around square floating objects.
    pub(crate) fn place_paragraph_wrapped(
        &mut self,
        style: &ParaStyle,
        pieces: &[Piece],
        links: &[(usize, usize, LinkTarget)],
        images: &[MeasuredImage],
    ) {
        self.place_paragraph_wrapped_from(style, pieces, links, images, 0, true);
    }
    /// Wrapped layout starting at piece `from`, for a paragraph whose remaining lines ran
    /// into a floating object after the first lines were already placed at full width.
    /// a floating object after the first lines were already placed at full width.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn place_paragraph_wrapped_from(
        &mut self,
        style: &ParaStyle,
        pieces: &[Piece],
        links: &[(usize, usize, LinkTarget)],
        images: &[MeasuredImage],
        from: usize,
        first: bool,
    ) {
        let content = self.content_width();
        let mut from = from;
        let mut first = first;
        let mut guard = 0_usize;
        while from < pieces.len() {
            guard += 1;
            if guard > pieces.len() * 4 + 32 {
                break;
            }
            // Estimate the line height from the current font size to decide which
            // wrap band this line falls into.
            let estimate = self.max_size(
                pieces,
                &LineSpan {
                    start: from,
                    end: (from + 1).min(pieces.len()),
                },
            ) * 1.2;
            let (left, right) = self.floating_insets(self.cursor, self.cursor + estimate);
            let indent_left = style.left_indent.to_mm().max(0.0) + left;
            let indent_right = style.right_indent.to_mm().max(0.0) + right;
            let width = (content - indent_left - indent_right).max(1.0);
            let first_indent = if first {
                style.first_line_indent.to_mm()
            } else {
                0.0
            };
            let first_width = (width - first_indent).max(1.0);
            let (break_first, break_width) = self.break_widths(first_width, width);
            let font_size = self.max_size(
                &pieces[from..],
                &LineSpan {
                    start: 0,
                    end: pieces.len().saturating_sub(from),
                },
            );
            let lines =
                linebreak::break_lines_sized(&pieces[from..], break_first, break_width, font_size);
            let Some(relative) = lines.first() else {
                break;
            };
            let span = LineSpan {
                start: from + relative.start,
                end: from + relative.end,
            };
            // Trailing whitespace produces an empty span; stop instead of
            // re-emitting the same (empty) line forever.
            if span.end <= from {
                break;
            }
            let line_box = self.line_box(style, pieces, images, &span);
            // A line taller than the text area moves to the next page, unless we
            // are already at the top of one: then it overflows, or the loop would
            // never end.
            if self.cursor + line_box.height > self.bottom() + 1e-6
                && self.page_body
                && self.cursor > self.frame.top + 0.01
            {
                self.new_flow();
                continue;
            }
            let baseline = self.cursor + line_box.ascent;
            let last = span.end >= pieces.len();
            if first {
                self.apply_pending_page_marks();
            }
            self.emit_line(
                style, pieces, &span, first, last, baseline, links, images, left,
            );
            self.cursor += line_box.height;
            from = span.end;
            first = false;
        }
        self.pending_space_after = style.space_after.to_mm().max(0.0);
    }

    /// How many lines, starting from line `start`, still fit entirely in the
    /// current frame.
    pub(crate) fn lines_that_fit(
        &self,
        style: &ParaStyle,
        pieces: &[Piece],
        images: &[MeasuredImage],
        lines: &[LineSpan],
        start: usize,
        bottom: f64,
    ) -> usize {
        let mut y = self.cursor;
        let mut count = 0;
        for line in &lines[start..] {
            let height = self.line_box(style, pieces, images, line).height;
            if y + height > bottom + 1e-6 {
                break;
            }
            y += height;
            count += 1;
        }
        count
    }

    /// Measure a paragraph: style, line breaking pieces and line ranges.
    pub(crate) fn lay_out_paragraph(
        &mut self,
        paragraph: &Paragraph,
        total_pages: Option<usize>,
    ) -> LaidParagraph {
        let style = self.resolve_paragraph_style(&paragraph.style);
        let page_number = self.page_number();
        let (mut pieces, links, images) =
            self.measure_paragraph(paragraph, page_number, total_pages);
        let content = self.content_width();
        // Break lines against the full width here; paragraphs that overlap a
        // floating object are re-laid out line by line by
        // `place_paragraph_wrapped`.
        let indent_left = style.left_indent.to_mm().max(0.0);
        let indent_right = style.right_indent.to_mm().max(0.0);
        let width = (content - indent_left - indent_right).max(1.0);
        let first_width = (width - style.first_line_indent.to_mm()).max(1.0);
        Self::apply_tab_widths(
            &mut pieces,
            &style,
            indent_left,
            self.options.default_tab_step,
        );
        let (break_first, break_width) = self.break_widths(first_width, width);
        let font_size = self.max_size(
            &pieces,
            &LineSpan {
                start: 0,
                end: pieces.len(),
            },
        );
        let lines = linebreak::break_lines_sized(&pieces, break_first, break_width, font_size);
        // `w:beforeLines` / `w:afterLines` count lines of the paragraph's own font. One line is
        // its single line height: size times the font's line height, without the paragraph's
        // line spacing multiple (Word reports 12 pt for 11 pt SimSun where the multiple is 1.15).
        let mut style = style;
        if style.space_before_lines.is_some() || style.space_after_lines.is_some() {
            let empty = LineSpan { start: 0, end: 0 };
            let size = self.max_size(&pieces, &empty);
            let single = size * self.font_metrics(&pieces, &empty).1;
            // PowerPoint's percentage paragraph spacing follows the line height
            // (at least 1.2 times the font size) and its line-spacing multiple
            // (single spacing is a `MultipleEm(1.0)`); Word's `w:beforeLines`
            // does not, and Word never uses `MultipleEm`.
            let single = match style.line_spacing {
                LineSpacing::MultipleEm(factor) if factor.is_finite() && factor > 0.0 => {
                    single.max(size * 1.2) * factor
                }
                _ => single,
            };
            if let Some(lines) = style.space_before_lines {
                style.space_before = Twips::from_mm(single * lines / 100.0);
            }
            if let Some(lines) = style.space_after_lines {
                style.space_after = Twips::from_mm(single * lines / 100.0);
            }
        }
        LaidParagraph {
            style,
            pieces,
            links,
            images,
            lines,
            inset_left: 0.0,
        }
    }

    /// Lay out a paragraph inside the frame, up to the bottom boundary `limit`;
    /// returns (next line not yet laid out, total line count).
    ///
    /// When `force` is true at least one line is laid out, so that splitting
    /// always makes progress.
    pub(crate) fn place_paragraph_bounded(
        &mut self,
        paragraph: &Paragraph,
        start_line: usize,
        limit: f64,
        force: bool,
    ) -> (usize, usize) {
        let LaidParagraph {
            style,
            pieces,
            links,
            images,
            lines,
            inset_left,
        } = self.lay_out_paragraph(paragraph, self.total_pages);
        let line_count = lines.len();
        if start_line == 0 {
            self.begin_paragraph_spacing(&style);
        }
        let mut index = start_line;
        while index < line_count {
            let line = &lines[index];
            // The line box height and baseline are both driven by the font
            // metrics; images stretch the line box by their height.
            let line_box = self.line_box(&style, &pieces, &images, line);
            let height = line_box.height;
            let fits = self.cursor + height <= limit + 1e-6;
            if !fits && !(force && index == start_line) {
                break;
            }
            let baseline = self.cursor + line_box.ascent;
            self.emit_line(
                &style,
                &pieces,
                line,
                index == 0,
                index + 1 == line_count,
                baseline,
                &links,
                &images,
                inset_left,
            );
            self.cursor += height;
            index += 1;
        }
        if index >= line_count {
            self.pending_space_after = style.space_after.to_mm().max(0.0);
        }
        (index, line_count)
    }

    /// Lay out a cell/header paragraph with frame-local floating exclusions.
    ///
    /// Uses a piece index as the continuation position so a paragraph split
    /// across row fragments resumes at the right character.
    pub(crate) fn place_paragraph_bounded_wrapped(
        &mut self,
        paragraph: &Paragraph,
        start_piece: usize,
        limit: f64,
        force: bool,
    ) -> (usize, usize, bool) {
        let LaidParagraph {
            style,
            pieces,
            links,
            images,
            lines: _,
            inset_left: _,
        } = self.lay_out_paragraph(paragraph, self.total_pages);
        let total = pieces.len();
        if start_piece == 0 {
            self.begin_paragraph_spacing(&style);
        }
        let mut from = start_piece;
        let mut placed = false;
        while from < total {
            let estimate = self.max_size(
                &pieces,
                &LineSpan {
                    start: from,
                    end: (from + 1).min(total),
                },
            ) * 1.2;
            let (left, right) = self.floating_insets(self.cursor, self.cursor + estimate);
            let indent_left = style.left_indent.to_mm().max(0.0) + left;
            let indent_right = style.right_indent.to_mm().max(0.0) + right;
            let width = (self.frame.width - indent_left - indent_right).max(1.0);
            let first_indent = if from == 0 {
                style.first_line_indent.to_mm()
            } else {
                0.0
            };
            let first_width = (width - first_indent).max(1.0);
            let (break_first, break_width) = self.break_widths(first_width, width);
            let font_size = self.max_size(
                &pieces[from..],
                &LineSpan {
                    start: 0,
                    end: pieces.len().saturating_sub(from),
                },
            );
            let lines =
                linebreak::break_lines_sized(&pieces[from..], break_first, break_width, font_size);
            let Some(relative) = lines.first() else {
                break;
            };
            let span = LineSpan {
                start: from + relative.start,
                end: from + relative.end,
            };
            if span.end <= from {
                break;
            }
            let line_box = self.line_box(&style, &pieces, &images, &span);
            let fits = self.cursor + line_box.height <= limit + 1e-6;
            if !fits && !(force && from == start_piece) {
                break;
            }
            let baseline = self.cursor + line_box.ascent;
            self.emit_line(
                &style,
                &pieces,
                &span,
                from == 0,
                span.end >= total,
                baseline,
                &links,
                &images,
                left,
            );
            self.cursor += line_box.height;
            from = span.end;
            placed = true;
        }
        if from >= total {
            self.pending_space_after = style.space_after.to_mm().max(0.0);
        }
        (from, total, placed)
    }

    /// Height of one line: single spacing is computed from the font's
    /// ascent/descent/lineGap, and the multiplier and fixed line spacing adjust
    /// that base.
    pub(crate) fn line_height(&self, style: &ParaStyle, pieces: &[Piece], line: &LineSpan) -> f64 {
        let size = self.max_size(pieces, line);
        let (_, height_em) = self.font_metrics(pieces, line);
        let single = size * height_em;
        let base = match style.line_spacing {
            LineSpacing::Single => single,
            LineSpacing::Multiple(factor) if factor.is_finite() && factor > 0.0 => single * factor,
            LineSpacing::Multiple(_) => single,
            LineSpacing::MultipleEm(factor) if factor.is_finite() && factor > 0.0 => {
                single.max(size * 1.2) * factor
            }
            LineSpacing::MultipleEm(_) => single,
            LineSpacing::Exact(value) => value.to_mm().max(0.1),
            LineSpacing::AtLeast(value) => value.to_mm().max(single),
            _ => single,
        };
        if base <= 0.0 { single } else { base }
    }

    /// Vertical metrics of the line's primary font: (ascent, single line height),
    /// in em.
    pub(crate) fn font_metrics(&self, pieces: &[Piece], line: &LineSpan) -> (f64, f64) {
        // An empty line (an empty paragraph or a whitespace-only one) has no
        // pieces in its span; a line opened by a manual break uses the break
        // run's style, otherwise fall back to all pieces of the paragraph.
        let range = if line.start < line.end {
            &pieces[line.start..line.end]
        } else if line.start > 0 {
            &pieces[line.start - 1..line.start]
        } else {
            pieces
        };
        let mut best: Option<(usize, (f64, f64))> = None;
        // The primary face is the one that sets most of the largest pieces on
        // the line: a bullet marker's own font must not change the line height
        // or the baseline of the text beside it.
        let Some(max_size) = range
            .iter()
            .filter_map(|piece| self.styles.get(piece.style))
            .map(|style| style.size)
            .max()
        else {
            return (0.8, 1.2);
        };
        let mut counted: Vec<(FontKey, usize)> = Vec::new();
        for piece in range {
            let Some(style) = self.styles.get(piece.style) else {
                continue;
            };
            if style.size != max_size {
                continue;
            }
            let key = FontKey::new(&style.family.name, style.bold, style.italic);
            if let Some(entry) = counted.iter_mut().find(|(seen, _)| *seen == key) {
                entry.1 += 1;
            } else {
                counted.push((key, 1));
            }
        }
        for (key, count) in counted {
            let metrics = match self.fonts.get(&key) {
                Some(font) => (font.ascender.max(0.1), font.line_height()),
                // Fall back to empirical values when the font could not be
                // resolved, matching the old behavior.
                None => (0.8, 1.2),
            };
            if best.is_none_or(|(best_count, _)| count > best_count) {
                best = Some((count, metrics));
            }
        }
        best.map(|(_, metrics)| metrics).unwrap_or((0.8, 1.2))
    }

    /// Line box height and baseline offset (relative to the line box top) of one
    /// line.
    pub(crate) fn line_box(
        &self,
        style: &ParaStyle,
        pieces: &[Piece],
        images: &[MeasuredImage],
        line: &LineSpan,
    ) -> LineBox {
        let size = self.max_size(pieces, line);
        let (image_height, image_depth) = line_image_metrics(pieces, line, images);
        let (ascent_em, _) = self.font_metrics(pieces, line);
        let height = self
            .line_height(style, pieces, line)
            .max(image_height + image_depth + 0.2 * size);
        // Baseline: text is shifted down by the font ascent, and sits on the image
        // bottom when the line contains an image. Multiple line spacing scales
        // the baseline offset together with the line height, so percentage
        // spacing adds leading above the glyphs as PowerPoint does.
        let spacing = match style.line_spacing {
            LineSpacing::Multiple(factor) | LineSpacing::MultipleEm(factor) if factor > 1.0 => {
                factor
            }
            _ => 1.0,
        };
        let ascent = (size * ascent_em * spacing).max(image_height);
        let ascent = ascent.min((height - 0.1).max(0.0));
        LineBox { height, ascent }
    }

    pub(crate) fn max_size(&self, pieces: &[Piece], line: &LineSpan) -> f64 {
        // Empty lines fall back to the piece before them (the break run's
        // style, or the paragraph mark for an empty paragraph) and a fully
        // empty paragraph falls back to the default text size so it still
        // occupies a normal line.
        let range = if line.start < line.end {
            &pieces[line.start..line.end]
        } else if line.start > 0 {
            &pieces[line.start - 1..line.start]
        } else {
            pieces
        };
        let size = range
            .iter()
            .filter_map(|piece| self.styles.get(piece.style))
            .map(|style| style.size.to_mm())
            .fold(0.0_f64, f64::max);
        if size > 0.0 {
            size
        } else {
            TextStyle::default().size.to_mm()
        }
    }

    // ---- Measurement ----

    pub(crate) fn measure_paragraph(
        &mut self,
        paragraph: &Paragraph,
        page_number: usize,
        total_pages: Option<usize>,
    ) -> Measured {
        let mut pieces = Vec::new();
        let mut links = Vec::new();
        let mut images = Vec::new();
        self.measure_inlines(
            &paragraph.runs,
            page_number,
            total_pages,
            &mut pieces,
            &mut links,
            &mut images,
        );
        // An empty paragraph still occupies one line, whose height is that of the paragraph
        // mark. A zero-width piece carries the mark's character style for the metric
        // calculation; it names no image, so nothing is drawn for it and no text is emitted.
        if pieces.is_empty()
            && let Some(mark) = &paragraph.mark
        {
            let style = self.resolve_char_style(mark, None);
            let index = self.intern_style(&style);
            pieces.push(Piece::object(0.0, index, usize::MAX));
        }
        (pieces, links, images)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn measure_inlines(
        &mut self,
        inlines: &[Inline],
        page_number: usize,
        total_pages: Option<usize>,
        pieces: &mut Vec<Piece>,
        links: &mut Vec<(usize, usize, LinkTarget)>,
        images: &mut Vec<MeasuredImage>,
    ) {
        for inline in inlines {
            match inline {
                Inline::Text(run) => {
                    let style = self.resolve_char_style(&run.style, run.style_id.as_deref());
                    let index = self.intern_style(&style);
                    self.push_text(&run.text, &style, index, pieces);
                }
                Inline::Link(link) => {
                    let start = pieces.len();
                    self.measure_inlines(
                        &link.runs,
                        page_number,
                        total_pages,
                        pieces,
                        links,
                        images,
                    );
                    if pieces.len() > start {
                        links.push((start, pieces.len(), link.target.clone()));
                    }
                }
                Inline::Field(field) => {
                    let style = self.resolve_char_style(&TextStyle::default(), None);
                    let index = self.intern_style(&style);
                    let text = match &field.kind {
                        FieldKind::PageNumber => page_number.to_string(),
                        FieldKind::TotalPages => total_pages
                            .map(|total| total.to_string())
                            .unwrap_or_default(),
                        FieldKind::LeftMark => self.left_mark_text(page_number).unwrap_or_default(),
                        FieldKind::RightMark => {
                            self.right_mark_text(page_number).unwrap_or_default()
                        }
                        _ => field.cached_text.clone().unwrap_or_default(),
                    };
                    self.push_text(&text, &style, index, pieces);
                }
                Inline::Note(note) => {
                    // Reference marker: a smaller number laid out as normal text;
                    // page-bottom space for the note area is reserved at
                    // placement time.
                    let mut style = self.resolve_char_style(&TextStyle::default(), None);
                    style.size = Twips(style.size.0 * 7 / 10);
                    let index = self.intern_style(&style);
                    let number = self.note_number(*note);
                    let text = number.to_string();
                    let start = pieces.len();
                    self.push_text(&text, &style, index, pieces);
                    if let Some(first) = pieces.get_mut(start) {
                        first.note = Some(*note);
                    }
                }
                Inline::Image(image) => {
                    let style = self.resolve_char_style(&TextStyle::default(), None);
                    let index = self.intern_style(&style);
                    match self.image_size_of(image.image, image.size) {
                        Some((width, height)) => {
                            images.push(MeasuredImage {
                                asset: image.image,
                                width,
                                height,
                                depth: 0.0,
                                content: None,
                            });
                            pieces.push(Piece::object(width, index, images.len() - 1));
                        }
                        None => {
                            self.diagnostic(
                                DiagnosticCode::Image,
                                "inline image has no resource; skipped",
                            );
                        }
                    }
                }
                Inline::Math(math) => {
                    let style = self.resolve_char_style(&math.style, None);
                    let index = self.intern_style(&style);
                    match ofdbox_folio_math::layout_math(
                        &math.source,
                        math.display,
                        style.size.to_mm(),
                        style.color.clone(),
                    ) {
                        Ok(layout) => {
                            images.push(MeasuredImage {
                                asset: ofdbox_folio_ir::AssetId::UNASSIGNED,
                                width: layout.width,
                                height: layout.height,
                                depth: layout.depth,
                                content: Some(Arc::new(layout.elements)),
                            });
                            pieces.push(Piece::object(layout.width, index, images.len() - 1));
                        }
                        Err(error) => {
                            self.diagnostic(
                                DiagnosticCode::Unsupported,
                                format!("math formula could not be laid out: {error}"),
                            );
                            // Keep the source visible in text-only fallback output.
                            let fallback = if math.display {
                                format!("$${}$$", math.source)
                            } else {
                                format!("${}$", math.source)
                            };
                            self.push_text(&fallback, &style, index, pieces);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn push_text(
        &mut self,
        text: &str,
        style: &TextStyle,
        index: usize,
        pieces: &mut Vec<Piece>,
    ) {
        let key = FontKey::new(&style.family.name, style.bold, style.italic);
        let size = style.size.to_mm();
        let tracking = style.letter_spacing.to_mm();
        let chars: Vec<char> = text.chars().collect();
        for (position, &ch) in chars.iter().enumerate() {
            if ch == '\n' {
                pieces.push(Piece::text('\n', 0.0, index));
                continue;
            }
            if ch == '\t' || ch == '\u{001F}' {
                // A tab's width can only be determined once the current x is
                // known, so it is recorded as 0 during measurement. U+001F
                // marks the tab that follows a generated list marker.
                let mut piece = Piece::text('\t', 0.0, index);
                piece.marker_tab = ch == '\u{001F}';
                pieces.push(piece);
                continue;
            }
            // Take the width from the face that will draw the character: the
            // style's own font, then its declared fallbacks, then the generic
            // face. Only when none has it is the character counted as missing.
            // A space that sits next to Chinese text borrows the East Asian
            // face's width, which is what makes such a space as wide as
            // PowerPoint draws it.
            let previous = pieces.last().map(|piece| piece.ch);
            let next = chars.get(position + 1).copied();
            let east_asian_space = ch == ' '
                && (previous.is_some_and(scripts::is_east_asian)
                    || next.is_some_and(scripts::is_east_asian));
            let (width, missing) = if east_asian_space {
                self.fonts.advance_east_asian(&key, ch)
            } else {
                self.fonts.advance(&key, ch)
            };
            if missing {
                self.missing_chars += 1;
            }
            // The run's tracking is an absolute amount, so it is added to the
            // face advance rather than scaled with the font size.
            pieces.push(Piece::text(ch, width * size + tracking, index));
            // East Asian typography puts a gap between Chinese and Latin text.
            // It belongs to the advance of the character before the boundary, so
            // the glyphs after it shift and a line break can still drop it.
            if let Some(previous) = pieces.len().checked_sub(2)
                && let Some(piece) = pieces.get_mut(previous)
                && scripts::needs_gap(piece.ch, ch)
            {
                piece.width += scripts::gap(size);
            }
        }
    }

    pub(crate) fn image_size_of(
        &mut self,
        id: ofdbox_folio_ir::AssetId,
        size: Option<(Twips, Twips)>,
    ) -> Option<(f64, f64)> {
        if let Some((width, height)) = size {
            return Some((width.to_mm(), height.to_mm()));
        }
        let asset = self.document.resources.image(id)?;
        let dpi = asset
            .dpi
            .map(|(x, _)| x)
            .unwrap_or(self.options.default_image_dpi);
        let dpi_x = if dpi.is_finite() && dpi > 0.0 {
            dpi
        } else {
            self.options.default_image_dpi
        };
        let dpi_y = asset
            .dpi
            .map(|(_, y)| y)
            .filter(|y| y.is_finite() && *y > 0.0)
            .unwrap_or(dpi_x);
        Some((
            f64::from(asset.pixel_width) / dpi_x * 25.4,
            f64::from(asset.pixel_height) / dpi_y * 25.4,
        ))
    }

    // ---- Placement ----

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_line(
        &mut self,
        style: &ParaStyle,
        pieces: &[Piece],
        line: &LineSpan,
        first: bool,
        last: bool,
        baseline: f64,
        links: &[(usize, usize, LinkTarget)],
        images: &[MeasuredImage],
        inset_left: f64,
    ) {
        if line.is_empty() {
            return;
        }
        let indent_left = style.left_indent.to_mm().max(0.0) + inset_left;
        let first_indent = if first {
            style.first_line_indent.to_mm()
        } else {
            0.0
        };
        let mut x = self.frame.left + indent_left + first_indent;
        let width = self.content_width() - indent_left - style.right_indent.to_mm().max(0.0);
        let natural: f64 = pieces[line.start..line.end]
            .iter()
            .map(|piece| piece.width)
            .sum();
        let mut extra = vec![0.0_f64; line.len()];

        // Justification: the last line is left-aligned; spaces are stretched
        // first, and when there are none the slack is distributed between
        // characters.
        if style.align == Align::Justify && !last && width > natural + 1e-6 {
            let slack = width - natural;
            let spaces: Vec<usize> = (line.start..line.end)
                .filter(|index| pieces[*index].is_space())
                .collect();
            if !spaces.is_empty() {
                let each = slack / spaces.len() as f64;
                for index in spaces {
                    extra[index - line.start] = each;
                }
            } else if line.len() > 1 {
                let each = slack / (line.len() - 1) as f64;
                for slot in extra.iter_mut().take(line.len() - 1) {
                    *slot = each;
                }
            }
        } else {
            let slack = width - natural;
            // A non-wrapping line may be wider than the box; centre or right
            // align it against the box anyway, letting it overflow both sides.
            let slack = if self.no_wrap { slack } else { slack.max(0.0) };
            match style.align {
                Align::Center => x += slack / 2.0,
                Align::Right => x += slack,
                _ => {}
            }
        }

        let line_size = self.max_size(pieces, line);
        let line_start_item = self.page.items.len() as u32;
        let mut positions = Vec::with_capacity(line.len());
        let mut pending: Vec<(char, u32, f64, f64)> = Vec::new();
        let mut pending_style: Option<(usize, TextStyle, Arc<FontAsset>)> = None;
        let mut pending_origin = 0.0_f64;
        for (offset, index) in (line.start..line.end).enumerate() {
            positions.push(x);
            let piece = pieces[index];
            if piece.is_tab() {
                self.flush_pending_text(
                    &mut pending_style,
                    &mut pending,
                    pending_origin,
                    baseline,
                    line_size,
                );
                // A tab pushes x to the next tab stop and draws a leader when
                // needed.
                x = self.place_tab(style, pieces, line, index, x, baseline);
                continue;
            }
            let advance = piece.width + extra[offset];
            if let Some(object) = piece.object {
                self.flush_pending_text(
                    &mut pending_style,
                    &mut pending,
                    pending_origin,
                    baseline,
                    line_size,
                );
                if let Some(image) = images.get(object) {
                    self.place_image(image, x, baseline, piece.width);
                }
            } else {
                let Some((piece_style, font, glyph)) = self.resolve_text_piece(piece) else {
                    continue;
                };
                let same_run = pending_style
                    .as_ref()
                    .is_some_and(|(style_index, _, run_font)| {
                        *style_index == piece.style && Arc::ptr_eq(run_font, &font)
                    });
                if pending_style.is_some() && !same_run {
                    self.flush_pending_text(
                        &mut pending_style,
                        &mut pending,
                        pending_origin,
                        baseline,
                        line_size,
                    );
                }
                if pending_style.is_none() {
                    pending_origin = x;
                    pending_style = Some((piece.style, piece_style, font));
                }
                pending.push((piece.ch, glyph, x, piece.width));
            }
            x += advance;
        }
        self.flush_pending_text(
            &mut pending_style,
            &mut pending,
            pending_origin,
            baseline,
            line_size,
        );
        let line_end_item = self.page.items.len() as u32;
        // Footnote references on this line must reserve page-bottom space on this
        // page.
        if !self.in_frame {
            self.reserve_notes_in_line(pieces, line);
        }

        // Line box and baseline.
        let line_width = (x - self.frame.left - indent_left).max(0.0);
        let bbox = Rect::new(
            self.frame.left + indent_left,
            baseline - self.max_size(pieces, line),
            line_width,
            self.max_size(pieces, line) * 1.2,
        );
        let mut bbox = bbox;
        for item in &self.page.items[line_start_item as usize..line_end_item as usize] {
            bbox = union(bbox, item.bbox);
        }
        if line_end_item > line_start_item {
            self.page.lines.push(TextLine {
                items: line_start_item..line_end_item,
                bbox,
                baseline,
            });
        }

        // Link areas.
        for (start, end, target) in links {
            let from = (*start).max(line.start);
            let to = (*end).min(line.end);
            if from >= to {
                continue;
            }
            let left = positions[from - line.start];
            let right = positions[(to - 1) - line.start] + pieces[to - 1].width;
            self.page.links.push(LinkArea {
                rect: Rect::new(
                    left,
                    baseline - self.max_size(pieces, line),
                    right - left,
                    self.max_size(pieces, line) * 1.2,
                ),
                target: target.clone(),
            });
        }
    }

    /// Tab placement: push x to the next tab stop and draw a leader when needed.
    ///
    /// The width of the text after the tab stop is already known from
    /// measurement (excluding the tab itself), so right / center / decimal
    /// alignment can all be computed here in one go: first measure the width
    /// from the tab to the end of the line, then decide the start position from
    /// it, and finally fill the remaining gap with the leader.
    pub(crate) fn place_tab(
        &mut self,
        style: &ParaStyle,
        pieces: &[Piece],
        line: &LineSpan,
        index: usize,
        x: f64,
        baseline: f64,
    ) -> f64 {
        // Only align up to the end of this line; trailing whitespace does not
        // participate.
        let mut remaining = 0.0;
        let mut decimal_width = None;
        for piece in &pieces[index + 1..line.end] {
            let piece = *piece;
            if piece.is_tab() {
                break;
            }
            if decimal_width.is_none() && piece.ch == '.' {
                // Width left of the decimal point: move the decimal point itself
                // onto the tab stop.
                decimal_width = Some(remaining);
            }
            remaining += piece.width;
        }

        let left = self.frame.left;
        // Body right edge: neither the tab stop nor the following content may
        // cross it.
        let right = left + self.content_width();
        // A list marker's tab keeps its fixed half-inch step; author tabs use
        // the document's default tab step (one inch in PowerPoint).
        let default_step = if pieces[index].marker_tab {
            12.5
        } else {
            self.options.default_tab_step
        };
        let stop = style
            .tabs
            .iter()
            .filter(|stop| stop.position.to_mm() > x - left + 0.01)
            .min_by(|a, b| a.position.cmp(&b.position));
        let (target, align, leader) = match stop {
            Some(stop) => (
                (left + stop.position.to_mm().max(0.0)).min(right),
                stop.align,
                stop.leader,
            ),
            None => {
                // No explicit tab stop: advance by the default step to the next
                // grid position.
                let offset = x - left;
                let next = ((offset / default_step).floor() + 1.0) * default_step;
                ((left + next).min(right), TabAlign::Left, TabLeader::None)
            }
        };

        // Tab stop declared outside the body width: clip to the right edge and
        // record a diagnostic.
        if let Some(stop) = stop
            && stop.position.to_mm() > self.content_width() + 0.01
        {
            self.diagnostic(
                DiagnosticCode::Geometry,
                "tab stop exceeds the body width; clipped to the right edge",
            );
        }
        let mut start = match align {
            TabAlign::Left => target,
            TabAlign::Right => target - remaining,
            TabAlign::Center => target - remaining / 2.0,
            TabAlign::Decimal => match decimal_width {
                Some(width) => target - width,
                None => target - remaining,
            },
            _ => target,
        };
        // The content after the tab stop does not fit in the remaining space: stop
        // right-aligning and place it directly after the preceding text to avoid
        // overlap.
        if start < x {
            self.diagnostic(
                DiagnosticCode::Geometry,
                "content after the tab stop does not fit; placed directly after the preceding text",
            );
            start = x;
        }
        // Still out of bounds (tab stop declared outside the page margins): clip to
        // the body right edge.
        let start = start.min((right - remaining).max(x));

        if start > x + 0.4 {
            let color = self
                .styles
                .get(pieces[index].style)
                .map(|style| style.color.clone())
                .unwrap_or(Rgba::BLACK);
            self.draw_leader(leader, x, start, baseline, color);
        }
        start
    }

    /// Give tab pieces the width they advance on the first line, so line breaking
    /// and justification see the same left tab stops the emission uses. Tabs
    /// aligned right, centre or on a decimal keep zero width: their content is
    /// placed against the stop rather than after it.
    fn apply_tab_widths(
        pieces: &mut [Piece],
        style: &ParaStyle,
        indent_left: f64,
        default_step: f64,
    ) {
        let mut x = indent_left + style.first_line_indent.to_mm();
        for piece in pieces {
            if piece.ch == '\n' {
                x = indent_left;
                continue;
            }
            if !piece.is_tab() {
                x += piece.width;
                continue;
            }
            let default_step = if piece.marker_tab { 12.5 } else { default_step };
            let stop = style
                .tabs
                .iter()
                .filter(|stop| stop.position.to_mm() > x + 0.01)
                .min_by(|a, b| a.position.cmp(&b.position));
            let (target, align) = match stop {
                Some(stop) => (stop.position.to_mm(), stop.align),
                None => {
                    let next = ((x / default_step).floor() + 1.0) * default_step;
                    (next, TabAlign::Left)
                }
            };
            if align == TabAlign::Left && target > x {
                piece.width = target - x;
                x = target;
            }
        }
    }

    /// Draw the tab leader.
    pub(crate) fn draw_leader(
        &mut self,
        leader: TabLeader,
        from: f64,
        to: f64,
        baseline: f64,
        color: Rgba,
    ) {
        let style = match leader {
            TabLeader::None => return,
            TabLeader::Dot => StrokeStyle {
                width: 0.35,
                cap: LineCap::Round,
                join: LineJoin::Round,
                dash: vec![0.01, 1.1],
                dash_offset: 0.0,
                ..StrokeStyle::default()
            },
            TabLeader::Dash => StrokeStyle {
                width: 0.25,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: vec![1.5, 1.0],
                dash_offset: 0.0,
                ..StrokeStyle::default()
            },
            TabLeader::Line => StrokeStyle {
                width: 0.25,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: Vec::new(),
                dash_offset: 0.0,
                ..StrokeStyle::default()
            },
            _ => return,
        };
        let mut path = Path::new();
        path.move_to(Point::new(from, baseline));
        path.line_to(Point::new(to, baseline));
        self.page.scene.children.push(Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: None,
            stroke: Some(StrokePaint {
                paint: Paint::Color(color),
                style,
            }),
            rule: FillRule::NonZero,
        }));
    }

    fn resolve_text_piece(&mut self, piece: Piece) -> Option<(TextStyle, Arc<FontAsset>, u32)> {
        let style = self.styles.get(piece.style).cloned()?;
        let key = FontKey::new(&style.family.name, style.bold, style.italic);
        // Switch to another face when this one lacks the glyph: setting CJK text
        // in an English style is very common in mixed Chinese/English layout, and
        // the style's declared fallbacks are where the East Asian face lives.
        let (glyph, source) = match self.fonts.face_for(&key, piece.ch) {
            Some((data, source)) => (data.glyph(piece.ch), source),
            // No face has this glyph: still write .notdef so the text layer stays
            // complete, and the builder reports the character as missing.
            None => (0, GlyphSource::Primary),
        };
        let asset = match source {
            GlyphSource::Primary => self.font_asset(&key),
            GlyphSource::Family(family) => self.font_asset(&family),
            GlyphSource::Generic => self.fallback_asset(),
        }?;
        Some((style, asset, glyph))
    }

    /// Flush a pending group of same-style pieces into one text run.
    fn flush_pending_text(
        &mut self,
        pending_style: &mut Option<(usize, TextStyle, Arc<FontAsset>)>,
        pending: &mut Vec<(char, u32, f64, f64)>,
        origin_x: f64,
        baseline: f64,
        line_size: f64,
    ) {
        let Some((_, style, font)) = pending_style.take() else {
            pending.clear();
            return;
        };
        if pending.is_empty() {
            return;
        }
        // Decorations span the whole run, so note its bounds before the glyphs
        // are moved into the run.
        let run_left = pending
            .iter()
            .map(|(_, _, x, _)| *x)
            .fold(f64::INFINITY, f64::min);
        let run_right = pending
            .iter()
            .map(|(_, _, x, advance)| x + advance)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut text = String::with_capacity(pending.len());
        let mut glyphs = Vec::with_capacity(pending.len());
        let mut clusters = Vec::with_capacity(pending.len());
        for (index, (ch, glyph, x, advance)) in pending.drain(..).enumerate() {
            text.push(ch);
            let index = index as u32;
            glyphs.push(ofdbox_folio_ir::Glyph {
                id: glyph,
                x: x - origin_x,
                y: 0.0,
                advance,
            });
            clusters.push(ofdbox_folio_ir::Cluster {
                text_start: index,
                text_end: index + 1,
                glyph_start: index,
                glyph_end: index + 1,
            });
        }
        let run = Arc::new(ofdbox_folio_ir::GlyphRun::new(text, glyphs, clusters));
        let size = style.size.to_mm();
        // Superscripts and subscripts are shifted from the shared line baseline.
        let baseline = if style.superscript {
            baseline - line_size * 0.33
        } else if style.subscript {
            baseline + line_size * 0.1
        } else {
            baseline
        };
        let mut transform = Matrix::translate(origin_x, baseline);
        // CJK fonts usually have no italic face; synthesize the slant with a shear.
        if style.italic && !font_is_italic(&font) {
            transform = Matrix::new(1.0, 0.0, -0.21, 1.0, 0.0, 0.0).then(transform);
        }
        // A run outline strokes the glyphs in the outline colour. Without one,
        // a bold run of a family without a bold face is thickened by stroking
        // the glyphs in the text colour.
        let stroke = if let Some(outline) = &style.outline {
            Some(StrokePaint {
                paint: Paint::Color(outline.color.clone()),
                style: StrokeStyle {
                    width: outline.width.max(0.01),
                    cap: LineCap::Round,
                    join: LineJoin::Round,
                    ..StrokeStyle::default()
                },
            })
        } else {
            (style.bold && !font_is_bold(&font)).then(|| StrokePaint {
                paint: Paint::Color(style.color.clone()),
                style: StrokeStyle {
                    width: (size * 0.03).max(0.01),
                    cap: LineCap::Round,
                    join: LineJoin::Round,
                    ..StrokeStyle::default()
                },
            })
        };
        let element = TextElement {
            font: Arc::clone(&font),
            font_size: size,
            transform,
            run: Arc::clone(&run),
            fill: Some(Paint::Color(style.color.clone())),
            stroke,
        };
        self.page.scene.children.push(Element::Text(element));
        // Underline and strikethrough are drawn as thin filled rules across
        // the run, just below the baseline and through the glyph bodies.
        if style.underline || style.strike {
            let thickness = (size * 0.06).max(0.05);
            if style.underline {
                self.page.scene.children.push(Self::rule_element(
                    run_left,
                    run_right,
                    baseline + size * 0.09,
                    thickness,
                    style.color.clone(),
                ));
            }
            if style.strike {
                self.page.scene.children.push(Self::rule_element(
                    run_left,
                    run_right,
                    baseline - size * 0.3,
                    thickness,
                    style.color.clone(),
                ));
            }
        }
        let bbox = text_bbox(&run, size, transform);
        self.page.items.push(TextItem {
            run,
            transform,
            bbox,
            font,
            font_size: size,
        });
    }

    /// A filled horizontal rule from `left` to `right`, spanning
    /// `thickness` downwards from `top`.
    fn rule_element(left: f64, right: f64, top: f64, thickness: f64, color: Rgba) -> Element {
        let mut path = Path::new();
        path.move_to(Point::new(left, top));
        path.line_to(Point::new(right, top));
        path.line_to(Point::new(right, top + thickness));
        path.line_to(Point::new(left, top + thickness));
        path.close();
        Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(color)),
            stroke: None,
            rule: FillRule::NonZero,
        })
    }

    /// Place an inline image or math box: its baseline sits on the line
    /// baseline.
    pub(crate) fn place_image(&mut self, image: &MeasuredImage, x: f64, baseline: f64, width: f64) {
        if let Some(content) = &image.content {
            let mut group = Group::new(Matrix::translate(x, baseline - image.height));
            group.children = (**content).clone();
            self.page.scene.children.push(Element::Group(group));
            return;
        }
        let Some(stored) = self.register_image(image.asset) else {
            return;
        };
        let height = image.height.max(0.1);
        let width = width.min(image.width).max(0.1);
        let transform = Matrix::scale(
            width / f64::from(stored.pixel_width.max(1)),
            height / f64::from(stored.pixel_height.max(1)),
        )
        .then(Matrix::translate(x, baseline - height));
        self.page.scene.children.push(Element::Image(ImageElement {
            image: stored,
            rect: Rect::default(),
            transform,
            alpha: 1.0,
        }));
    }

    /// Register a Flow image into the Fixed resource table and return the handle
    /// carrying its ID.
    pub(crate) fn register_image(
        &mut self,
        id: ofdbox_folio_ir::AssetId,
    ) -> Option<Arc<ImageAsset>> {
        let (format, encoded, pixel_width, pixel_height, dpi, mask, effects) = {
            let source = self.document.resources.image(id)?;
            (
                source.format,
                Arc::clone(&source.encoded),
                source.pixel_width,
                source.pixel_height,
                source.dpi,
                source.mask.clone(),
                source.effects.clone(),
            )
        };
        let mut asset = ImageAsset::new(format, encoded, pixel_width, pixel_height);
        if let Some((x, y)) = dpi {
            asset = asset.with_dpi(x, y);
        }
        if let Some(mask) = mask {
            asset = asset.with_mask(mask);
        }
        if !effects.is_empty() {
            asset = asset.with_effects(effects);
        }
        let id = self.fixed.resources.add_image(asset);
        self.fixed.resources.image(id).cloned()
    }

    pub(crate) fn place_image_block(&mut self, image: &ImageBlock) {
        let Some((mut width, mut height)) = self.image_size_of(image.image, image.size) else {
            self.diagnostic(
                DiagnosticCode::Image,
                "block image has no resource; skipped",
            );
            return;
        };
        let content = self.content_width();
        if width > content {
            let scale = content / width;
            width = content;
            height *= scale;
            self.diagnostic(
                DiagnosticCode::Approximation,
                "image is wider than the text area; scaled proportionally to fit",
            );
        }
        if height > self.bottom() - self.cursor && !self.in_frame && self.page_body {
            self.new_flow();
        }
        let available = self.bottom() - self.cursor;
        if height > available {
            let scale = available / height;
            height = available.max(1.0);
            width *= scale;
            self.diagnostic(
                DiagnosticCode::Approximation,
                "image is taller than the page area; scaled proportionally to fit the current page",
            );
        }
        let Some(stored) = self.register_image(image.image) else {
            return;
        };
        let x = self.frame.left
            + match image.align {
                Align::Center => (content - width) / 2.0,
                Align::Right => content - width,
                _ => 0.0,
            };
        let transform = Matrix::scale(
            width / f64::from(stored.pixel_width.max(1)),
            height / f64::from(stored.pixel_height.max(1)),
        )
        .then(Matrix::translate(x, self.cursor));
        self.page.scene.children.push(Element::Image(ImageElement {
            image: stored,
            rect: Rect::default(),
            transform,
            alpha: 1.0,
        }));
        self.cursor += height;
    }
}

fn font_is_bold(font: &FontAsset) -> bool {
    ttf_parser::Face::parse(font.data(), font.face_index())
        .map(|face| face.is_bold())
        .unwrap_or(false)
}

fn font_is_italic(font: &FontAsset) -> bool {
    ttf_parser::Face::parse(font.data(), font.face_index())
        .map(|face| face.is_italic())
        .unwrap_or(false)
}

fn cell_at_column(row: &Row, column: usize) -> Option<&ofdbox_folio_ir::Cell> {
    let mut current = 0_usize;
    for cell in &row.cells {
        if current == column {
            return Some(cell);
        }
        current += usize::try_from(cell.span.max(1)).unwrap_or(1);
    }
    None
}

/// Last row (exclusive) covered by a vertical merge starting at `row_index`.
fn vertical_merge_end(table: &Table, row_index: usize, column: usize) -> usize {
    let mut end = row_index + 1;
    while end < table.rows.len() {
        match cell_at_column(&table.rows[end], column) {
            Some(cell) if cell.v_merge == ofdbox_folio_ir::VMerge::Continue => end += 1,
            _ => break,
        }
    }
    end
}

fn shift_element_y(element: &mut Element, dy: f64) {
    match element {
        Element::Group(group) => group.transform.f += dy,
        Element::Path(path) => path.transform.f += dy,
        Element::Text(text) => text.transform.f += dy,
        Element::Image(image) => image.transform.f += dy,
        Element::Annotation(annotation) => annotation.info.rect.y += dy,
        Element::OptionalContent(optional) => {
            for child in &mut optional.children {
                shift_element_y(child, dy);
            }
        }
        _ => {}
    }
}
