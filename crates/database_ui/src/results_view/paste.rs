//! Copies cells as CSV and pastes what is on the clipboard.

use gpui::{ClipboardEntry, ClipboardItem, Context, Window};

use super::{
    ResultsView,
    vim::{Change, Mode},
};
use crate::{
    CopyCells, CopyRows, CopyRowsTo, PasteCells,
    clipboard_text::{ClippedShape, ClippedValue, Clipping},
    staged_changes::{InsertedValues, Value},
};

/// A mistyped count must not be able to exhaust the memory.
const MAX_PASTED_ROWS: usize = 10_000;

impl ResultsView {
    pub(super) fn copy_cells(&mut self, _: &CopyCells, _: &mut Window, cx: &mut Context<Self>) {
        let cells = match self.take_count() {
            Some(count) => self.cells_from_cursor(1, count, cx),
            None => self.table.read(cx).selected_cells(),
        };
        let mut rows = cells.iter().map(|&(row, _)| row).collect::<Vec<_>>();
        rows.dedup();
        let columns = cells
            .iter()
            .take_while(|&&(row, _)| Some(&row) == rows.first())
            .map(|&(_, column)| column)
            .collect::<Vec<_>>();
        self.copy(ClippedShape::Cells, &rows, &columns, cx);
    }

    pub(super) fn copy_rows(&mut self, _: &CopyRows, _: &mut Window, cx: &mut Context<Self>) {
        let rows = match self.take_count() {
            Some(count) => self.rows_from_cursor(count, cx),
            None => self.table.read(cx).selected_rows(),
        };
        self.copy_whole_rows(rows, cx);
    }

    pub(super) fn copy_rows_to(
        &mut self,
        action: &CopyRowsTo,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.take_count();
        let rows = self.rows_to(action.motion, count, cx);
        self.copy_whole_rows(rows, cx);
    }

    fn copy_whole_rows(&mut self, rows: Vec<usize>, cx: &mut Context<Self>) {
        let columns = (0..self.columns.len()).collect::<Vec<_>>();
        self.copy(ClippedShape::Rows, &rows, &columns, cx);
    }

    fn copy(
        &mut self,
        shape: ClippedShape,
        rows: &[usize],
        columns: &[usize],
        cx: &mut Context<Self>,
    ) {
        if rows.is_empty() || columns.is_empty() {
            return;
        }
        let value = |row, column| match self.current_value(row, column) {
            None => ClippedValue::Unset,
            Some(None) => ClippedValue::Null,
            Some(Some(text)) => ClippedValue::Text(text),
        };
        let clipping = Clipping {
            shape,
            columns: columns
                .iter()
                .filter_map(|&column| self.columns.get(column).cloned())
                .collect(),
            rows: rows
                .iter()
                .map(|&row| columns.iter().map(|&column| value(row, column)).collect())
                .collect(),
        };
        match clipping.text() {
            Ok(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string_with_json_metadata(text, clipping));
                if self.mode != Mode::Normal {
                    self.leave_visual_mode(cx);
                }
            }
            Err(error) => self.report_error(&error.context("copying failed"), cx),
        }
    }

    pub(super) fn paste(&mut self, _: &PasteCells, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        let times = self.take_count().unwrap_or(1);
        if self.is_occupied(cx) {
            return;
        }
        let clipping = cx.read_from_clipboard().and_then(|item| {
            item.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::String(string) => Some(
                    string
                        .metadata_json::<Clipping>()
                        .unwrap_or_else(|| Clipping::from_external(string.text())),
                ),
                _ => None,
            })
        });
        match clipping {
            Some(clipping) => self.apply_clipping(clipping, times, window, cx),
            None => self.report("There is no text to paste", cx),
        }
    }

    /// `times` repeats copied rows; cells are pasted once.
    pub(super) fn apply_clipping(
        &mut self,
        clipping: Clipping,
        times: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_rows = clipping.rows.len().saturating_mul(times);
        if clipping.shape == ClippedShape::Rows && new_rows > MAX_PASTED_ROWS {
            self.report(
                format!(
                    "Pasting {new_rows} rows at once is too many; the limit is {MAX_PASTED_ROWS}"
                ),
                cx,
            );
            return;
        }
        self.last_change = Some(Change::Paste {
            clipping: clipping.clone(),
            times,
        });
        match clipping.shape {
            ClippedShape::Rows => self.paste_rows(&clipping, times, window, cx),
            ClippedShape::Cells => self.paste_cells(&clipping, cx),
        }
    }

    fn paste_rows(
        &mut self,
        clipping: &Clipping,
        times: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_change_rows(cx) {
            return;
        }
        let Some(duplicable) = &self.duplicable else {
            self.report("The table's columns are still being read; paste again", cx);
            return;
        };
        // The same columns as in a duplicated row, found by name.
        let sources = duplicable
            .copied
            .iter()
            .filter_map(|&column| {
                let name = self.columns.get(column)?;
                let source = clipping.columns.iter().position(|copied| copied == name)?;
                Some((column, source))
            })
            .collect::<Vec<_>>();
        if sources.is_empty() {
            self.report("None of the copied columns can be set in a new row", cx);
            return;
        }
        let rows = clipping
            .rows
            .iter()
            .map(|values| {
                sources
                    .iter()
                    .filter_map(|&(column, source)| {
                        let value = staged_value(values.get(source)?)?;
                        Some((column, value))
                    })
                    .collect::<InsertedValues>()
            })
            .collect::<Vec<_>>();
        let rows = rows
            .iter()
            .cycle()
            .take(rows.len().saturating_mul(times))
            .cloned()
            .collect();
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        let first = self.staged.insert_rows(rows);
        self.sync_table(cx);
        self.table.update(cx, |table, cx| {
            table.select_cell(first, 0, window, cx);
        });
    }

    fn paste_cells(&mut self, clipping: &Clipping, cx: &mut Context<Self>) {
        let selected = self.table.read(cx).selected_cells();
        let is_filling = self.mode != Mode::Normal && clipping.single_value().is_some();
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        let mut targets = Vec::new();
        let mut outside = 0;
        if let Some(value) = clipping.single_value().filter(|_| is_filling) {
            targets.extend(selected.iter().map(|&cell| (cell, value)));
        } else {
            let Some(&(first_row, first_column)) = selected.first() else {
                return;
            };
            let shown = self.table.read(cx).visible_rows();
            let Some(start) = shown.iter().position(|&row| row == first_row) else {
                return;
            };
            for (row_offset, values) in clipping.rows.iter().enumerate() {
                for (column_offset, value) in values.iter().enumerate() {
                    let column = first_column + column_offset;
                    match shown.get(start + row_offset) {
                        Some(&row) if column < self.columns.len() => {
                            targets.push(((row, column), value));
                        }
                        _ => outside += 1,
                    }
                }
            }
        }

        let mut cells = Vec::new();
        let mut refused = 0;
        let mut reason = None;
        for ((row, column), value) in targets {
            let Some(value) = staged_value(value) else {
                continue;
            };
            match self.ensure_cell_editable(row, column, cx) {
                Ok(()) => cells.push((row, column, Some(value))),
                Err(error) => {
                    refused += 1;
                    reason = Some(error);
                }
            }
        }
        if cells.is_empty()
            && let Some(reason) = reason
        {
            self.report_error(&reason.context("can't paste here"), cx);
            return;
        }
        let pasted = cells.len();
        self.stage_cells(cells, cx);
        if refused == 0 && outside == 0 {
            return;
        }
        let noun = if pasted == 1 { "cell" } else { "cells" };
        let mut message = format!("Pasted {pasted} {noun}");
        if refused > 0 {
            message.push_str(&format!("; {refused} can't be edited"));
        }
        if outside > 0 {
            message.push_str(&format!("; {outside} didn't fit in the table"));
        }
        self.report(message, cx);
    }
}

/// `None` leaves the cell as it is.
fn staged_value(value: &ClippedValue) -> Option<Value> {
    match value {
        ClippedValue::Unset => None,
        ClippedValue::Null => Some(None),
        ClippedValue::Text(text) => Some(Some(text.clone())),
    }
}
