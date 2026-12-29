//! Local multi-column regions (`Block::Columns`).
//!
//! A local column region is laid out from the current cursor to the bottom of
//! the page, flows whole blocks through equal-width columns, and leaves the
//! surrounding flow below the tallest column on the final page. Regions that
//! do not fit in one column are paginated by filling complete columns per page;
//! the final page is balanced for `multicols` and left unbalanced for
//! `multicols*`.

use super::*;

const COLUMN_EPSILON: f64 = 0.01;

#[derive(Clone, Copy)]
struct ColumnGeometry {
    count: usize,
    width: f64,
    gap: f64,
}

fn column_geometry(available_width: f64, gap: f64, count: usize) -> ColumnGeometry {
    let count = count.max(1);
    let count_f = count as f64;
    let available = available_width.max(1.0);
    let max_gap = if count > 1 {
        ((available - count_f) / (count_f - 1.0)).max(0.0)
    } else {
        0.0
    };
    let gap = gap.max(0.0).min(max_gap);
    let width = ((available - gap * (count_f - 1.0)) / count_f).max(1.0);
    ColumnGeometry { count, width, gap }
}

fn inline_supported_in_columns(inline: &Inline) -> bool {
    match inline {
        Inline::Link(link) => link.runs.iter().all(inline_supported_in_columns),
        Inline::Note(_) => false,
        _ => true,
    }
}

fn blocks_supported_in_columns(blocks: &[Block]) -> bool {
    blocks.iter().all(|block| match block {
        Block::Paragraph(paragraph) => paragraph.runs.iter().all(inline_supported_in_columns),
        Block::Image(_) => true,
        Block::Table(table) => table.rows.iter().all(|row| {
            row.cells
                .iter()
                .all(|cell| blocks_supported_in_columns(&cell.blocks))
        }),
        Block::Row(row) => row
            .cells
            .iter()
            .all(|cell| blocks_supported_in_columns(&cell.blocks)),
        _ => false,
    })
}

impl<'a> Engine<'a> {
    pub(crate) fn place_columns(&mut self, columns: &ofdbox_folio_ir::ColumnsBlock) {
        let count = usize::from(columns.columns.max(1));
        if count <= 1 || columns.blocks.is_empty() {
            self.place_blocks(&columns.blocks);
            return;
        }
        if self.in_frame {
            self.warn("multicols inside a frame; laid out in one column");
            self.place_blocks(&columns.blocks);
            return;
        }
        if self.column_count > 1 {
            self.warn("multicols inside page-level columns; laid out in one column");
            self.place_blocks(&columns.blocks);
            return;
        }
        if !blocks_supported_in_columns(&columns.blocks) {
            self.warn("multicols content is not fully supported; laid out in one column");
            self.place_blocks(&columns.blocks);
            return;
        }

        self.flush_pending_space();
        let geometry = column_geometry(self.frame.width, columns.column_gap.to_mm(), count);
        let full_capacity = (self.page_height - self.margins.bottom - self.margins.top).max(0.0);
        for block in &columns.blocks {
            if self.measure_column_group(std::slice::from_ref(block), geometry.width)
                > full_capacity + COLUMN_EPSILON
            {
                self.warn("multicols block is taller than a column; laid out in one column");
                self.place_blocks(&columns.blocks);
                return;
            }
        }

        let mut start = 0usize;
        let mut region_top = self.cursor;
        loop {
            let capacity = (self.page_height - self.margins.bottom - region_top).max(0.0);
            if capacity <= COLUMN_EPSILON {
                if region_top > self.margins.top + COLUMN_EPSILON {
                    self.in_frame = false;
                    self.new_page();
                    self.start_page_body();
                    region_top = self.margins.top;
                    continue;
                }
                self.finish_columns_fallback(&columns.blocks, start, region_top);
                return;
            }

            let remaining = &columns.blocks[start..];
            let groups = self.fill_columns(remaining, geometry.width, capacity, geometry.count);
            let all_fit = groups
                .last()
                .is_some_and(|(_, end)| *end == remaining.len());
            let groups = if all_fit && columns.balanced {
                self.balance_columns(remaining, geometry.width, capacity, geometry.count)
            } else {
                groups
            };
            if groups.is_empty() {
                if region_top > self.margins.top + COLUMN_EPSILON {
                    self.in_frame = false;
                    self.new_page();
                    self.start_page_body();
                    region_top = self.margins.top;
                    continue;
                }
                self.finish_columns_fallback(&columns.blocks, start, region_top);
                return;
            }

            let advance = groups.last().map_or(0, |(_, end)| *end);
            let max_bottom = self.render_columns(remaining, &groups, geometry, region_top);
            start += advance;
            if start < columns.blocks.len() {
                self.in_frame = false;
                self.new_page();
                self.start_page_body();
                region_top = self.margins.top;
                continue;
            }

            self.in_frame = false;
            self.frame = self.column_frame(0);
            self.cursor = max_bottom;
            self.pending_space_after = 0.0;
            self.last_contextual = false;
            return;
        }
    }

    fn finish_columns_fallback(&mut self, blocks: &[Block], start: usize, top: f64) {
        self.warn("multicols could not place content; remaining blocks laid out in one column");
        self.in_frame = false;
        self.frame = self.column_frame(0);
        self.cursor = top;
        self.pending_space_after = 0.0;
        self.place_blocks(&blocks[start..]);
    }

    /// Greedily fill columns with consecutive whole blocks. The returned ranges
    /// are relative to `blocks`; blocks that do not fit are not skipped.
    fn fill_columns(
        &mut self,
        blocks: &[Block],
        width: f64,
        limit: f64,
        max_columns: usize,
    ) -> Vec<(usize, usize)> {
        let mut groups = Vec::new();
        let mut start = 0usize;
        while start < blocks.len() && groups.len() < max_columns {
            let mut end = start + 1;
            if self.measure_column_group(&blocks[start..end], width) > limit + COLUMN_EPSILON {
                break;
            }
            while end < blocks.len()
                && self.measure_column_group(&blocks[start..end + 1], width)
                    <= limit + COLUMN_EPSILON
            {
                end += 1;
            }
            groups.push((start, end));
            start = end;
        }
        groups
    }

    fn balance_columns(
        &mut self,
        blocks: &[Block],
        width: f64,
        capacity: f64,
        count: usize,
    ) -> Vec<(usize, usize)> {
        let fallback = self.fill_columns(blocks, width, capacity, count);
        if !fallback.last().is_some_and(|(_, end)| *end == blocks.len()) {
            return fallback;
        }
        let mut low = 0.0;
        let mut high = capacity;
        for _ in 0..18 {
            let target = (low + high) / 2.0;
            let groups = self.fill_columns(blocks, width, target, count);
            if groups.last().is_some_and(|(_, end)| *end == blocks.len()) {
                high = target;
            } else {
                low = target;
            }
        }
        let candidate = self.fill_columns(blocks, width, high, count);
        if candidate
            .last()
            .is_some_and(|(_, end)| *end == blocks.len())
        {
            candidate
        } else {
            fallback
        }
    }

    fn render_columns(
        &mut self,
        blocks: &[Block],
        groups: &[(usize, usize)],
        geometry: ColumnGeometry,
        top: f64,
    ) -> f64 {
        let saved_frame = self.frame;
        let saved_cursor = self.cursor;
        let saved_in_frame = self.in_frame;
        let saved_pending = self.pending_space_after;
        let saved_contextual = self.last_contextual;

        let page_bottom = (self.page_height - self.margins.bottom).max(0.0);
        let mut max_bottom = top;
        self.in_frame = true;
        for (index, (start, end)) in groups.iter().enumerate() {
            let left = saved_frame.left + (geometry.width + geometry.gap) * index as f64;
            self.frame = Frame {
                left,
                width: geometry.width,
                top,
                bottom: page_bottom,
            };
            self.cursor = top;
            self.pending_space_after = 0.0;
            self.last_contextual = false;
            self.place_blocks(&blocks[*start..*end]);
            max_bottom = max_bottom.max(self.cursor);
        }

        self.frame = saved_frame;
        self.cursor = saved_cursor;
        self.in_frame = saved_in_frame;
        self.pending_space_after = saved_pending;
        self.last_contextual = saved_contextual;
        max_bottom
    }

    /// Measure a block group at column width without committing page content or
    /// progress state. The measurement frame starts at the top margin so
    /// paragraph spacing matches a real column frame that begins at its top.
    fn measure_column_group(&mut self, blocks: &[Block], width: f64) -> f64 {
        let saved_page = std::mem::take(&mut self.page);
        let saved_frame = self.frame;
        let saved_cursor = self.cursor;
        let saved_in_frame = self.in_frame;
        let saved_pending = self.pending_space_after;
        let saved_contextual = self.last_contextual;
        let saved_last_paragraph_top = self.last_paragraph_top;
        let saved_headings = self.headings.len();
        let saved_notes = self.page_notes.len();
        let saved_inset = self.bottom_inset;
        let saved_float_exclusions = self.float_exclusions.len();
        let saved_frame_exclusions = std::mem::take(&mut self.frame_exclusions);
        let saved_element_start = self.frame_element_start;
        let saved_float_bottom = self.frame_float_bottom;
        let saved_placed_floats = self.placed_float_rects.len();
        let saved_float_overlap = self.float_overlap_reported;
        let saved_page_body = self.page_body;
        let saved_page_started = self.page_started;
        let saved_pages = self.fixed.pages.len();
        let saved_missing_chars = self.missing_chars;
        let saved_body_element_start = self.body_element_start;
        let saved_diagnostics = self.fixed.report.diagnostics.len();

        let top = self.margins.top;
        self.in_frame = true;
        self.frame = Frame {
            left: 0.0,
            width,
            top,
            bottom: f64::MAX,
        };
        self.cursor = top;
        self.pending_space_after = 0.0;
        self.last_contextual = false;
        self.frame_exclusions.clear();
        for block in blocks {
            self.place_block(block);
        }
        let height = (self.cursor - top).max(0.0);

        self.page = saved_page;
        self.frame = saved_frame;
        self.cursor = saved_cursor;
        self.in_frame = saved_in_frame;
        self.pending_space_after = saved_pending;
        self.last_contextual = saved_contextual;
        self.last_paragraph_top = saved_last_paragraph_top;
        self.headings.truncate(saved_headings);
        self.page_notes.truncate(saved_notes);
        self.bottom_inset = saved_inset;
        self.float_exclusions.truncate(saved_float_exclusions);
        self.frame_exclusions = saved_frame_exclusions;
        self.frame_element_start = saved_element_start;
        self.frame_float_bottom = saved_float_bottom;
        self.placed_float_rects.truncate(saved_placed_floats);
        self.float_overlap_reported = saved_float_overlap;
        self.page_body = saved_page_body;
        self.page_started = saved_page_started;
        self.fixed.pages.truncate(saved_pages);
        self.missing_chars = saved_missing_chars;
        self.body_element_start = saved_body_element_start;
        self.fixed.report.diagnostics.truncate(saved_diagnostics);
        height
    }
}
