//! Makes the grid behave like a buffer in vim, with a cell for a character and a row for a line.
//! Every change is staged, and one command is one step to undo.

use gpui::{Context, KeystrokeEvent, Window};
use tabular_data_preview::{ExtendSelection, MoveFocusedCell, MoveUnit};

use super::{ResultsView, cell_input::Caret, editing::EditStart};
use crate::{
    ClearCells, ClearCount, DecrementCell, DeleteRows, DeleteRowsTo, EditFirstCell, EditLastCell,
    IncrementCell, NextCell, OpenRow, PreviousCell, PushCount, RepeatLastChange, ReplaceRow,
    RowMotion, SwapSelectionCorner, ToggleVisualLineMode, ToggleVisualMode,
    clipboard_text::Clipping,
    staged_changes::{InsertedValues, Value},
};

/// A count larger than any result is as good as this one.
const MAX_COUNT: usize = 1_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    Normal,
    Visual,
    VisualLine,
}

/// A change that "." can make again, with its extent.
#[derive(Clone, Debug)]
pub(super) enum Change {
    Replace {
        value: Value,
        rows: usize,
        columns: usize,
    },
    Clear {
        rows: usize,
        columns: usize,
    },
    DeleteRows {
        count: usize,
    },
    Increment {
        delta: i128,
    },
    Paste {
        clipping: Clipping,
        times: usize,
    },
}

impl ResultsView {
    pub(super) fn push_count(
        &mut self,
        &PushCount(digit): &PushCount,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.pending_count.unwrap_or(0) * 10 + digit;
        self.pending_count = Some(count.min(MAX_COUNT));
        cx.notify();
    }

    pub(super) fn take_count(&mut self) -> Option<usize> {
        self.pending_count.take()
    }

    /// Drops a count that the command after it didn't use.
    pub(super) fn drop_unused_count(
        &mut self,
        event: &KeystrokeEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_digit = event
            .action
            .as_ref()
            .is_some_and(|action| action.as_any().is::<PushCount>());
        if !is_digit && self.pending_count.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn clear_count(&mut self, _: &ClearCount, _: &mut Window, cx: &mut Context<Self>) {
        self.pending_count = None;
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_visual_mode(
        &mut self,
        _: &ToggleVisualMode,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_mode(Mode::Visual, cx);
    }

    pub(super) fn toggle_visual_line_mode(
        &mut self,
        _: &ToggleVisualLineMode,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_mode(Mode::VisualLine, cx);
    }

    fn toggle_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.mode == mode {
            self.leave_visual_mode(cx);
            return;
        }
        self.mode = mode;
        self.table.update(cx, |table, cx| {
            table.set_whole_row_selection(mode == Mode::VisualLine, cx);
        });
        cx.notify();
    }

    pub(super) fn leave_visual_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = Mode::Normal;
        self.table.update(cx, |table, cx| {
            table.set_whole_row_selection(false, cx);
            table.collapse_selection(cx);
        });
        cx.notify();
    }

    pub(super) fn swap_selection_corner(
        &mut self,
        _: &SwapSelectionCorner,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.table
            .update(cx, |table, cx| table.swap_selection_ends(cx));
    }

    /// Takes over a motion of the table if there is a count for it.
    pub(super) fn move_by_count(
        &mut self,
        action: &MoveFocusedCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_cursor_by_count(action.direction, action.unit, false, window, cx);
    }

    pub(super) fn extend_by_count(
        &mut self,
        action: &ExtendSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_cursor_by_count(action.direction, action.unit, true, window, cx);
    }

    fn move_cursor_by_count(
        &mut self,
        direction: tabular_data_preview::NavigationDirection,
        unit: MoveUnit,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(count) = self.take_count() else {
            return;
        };
        self.table.update(cx, |table, cx| {
            table.move_cursor(direction, unit, count, extend, window, cx);
        });
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn next_cell(&mut self, _: &NextCell, window: &mut Window, cx: &mut Context<Self>) {
        self.move_across_cells(true, window, cx);
    }

    pub(super) fn previous_cell(
        &mut self,
        _: &PreviousCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_across_cells(false, window, cx);
    }

    fn move_across_cells(&mut self, is_forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.take_count().unwrap_or(1);
        let extend = self.mode != Mode::Normal;
        self.table.update(cx, |table, cx| {
            table.move_across_cells(is_forward, count, extend, window, cx);
        });
        cx.notify();
    }

    /// The cells of a block that starts at the cursor, as far as the table reaches.
    pub(super) fn cells_from_cursor(
        &self,
        rows: usize,
        columns: usize,
        cx: &Context<Self>,
    ) -> Vec<(usize, usize)> {
        let Some((_, column)) = self.table.read(cx).focused_cell() else {
            return Vec::new();
        };
        let column_end = column.saturating_add(columns).min(self.columns.len());
        self.rows_from_cursor(rows, cx)
            .into_iter()
            .flat_map(|row| (column..column_end).map(move |column| (row, column)))
            .collect()
    }

    /// The row of the cursor and those shown below it, `count` in all.
    pub(super) fn rows_from_cursor(&self, count: usize, cx: &Context<Self>) -> Vec<usize> {
        let table = self.table.read(cx);
        let Some((focused, _)) = table.focused_cell() else {
            return Vec::new();
        };
        table
            .visible_rows()
            .into_iter()
            .skip_while(|&row| row != focused)
            .take(count)
            .collect()
    }

    /// The rows from the cursor to where the motion goes, in the order shown.
    pub(super) fn rows_to(
        &self,
        motion: RowMotion,
        count: Option<usize>,
        cx: &Context<Self>,
    ) -> Vec<usize> {
        let table = self.table.read(cx);
        let Some((focused, _)) = table.focused_cell() else {
            return Vec::new();
        };
        let mut rows = table.visible_rows();
        let Some(cursor) = rows.iter().position(|&row| row == focused) else {
            return Vec::new();
        };
        let last = rows.len().saturating_sub(1);
        let numbered = |otherwise: usize| count.map_or(otherwise, |count| count.saturating_sub(1));
        let target = match motion {
            RowMotion::Down => cursor.saturating_add(count.unwrap_or(1)),
            RowMotion::Up => cursor.saturating_sub(count.unwrap_or(1)),
            RowMotion::Last => numbered(last),
            RowMotion::First => numbered(0),
        }
        .min(last);
        rows.truncate(cursor.max(target) + 1);
        rows.split_off(cursor.min(target))
    }

    pub(super) fn delete_rows(
        &mut self,
        _: &DeleteRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        let rows = match self.take_count() {
            Some(count) => self.rows_from_cursor(count, cx),
            None => self.table.read(cx).selected_rows(),
        };
        self.toggle_deleted_rows(rows, cx);
    }

    pub(super) fn delete_rows_to(
        &mut self,
        action: &DeleteRowsTo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        let count = self.take_count();
        let rows = self.rows_to(action.motion, count, cx);
        self.toggle_deleted_rows(rows, cx);
    }

    fn toggle_deleted_rows(&mut self, rows: Vec<usize>, cx: &mut Context<Self>) {
        if rows.is_empty() || !self.can_change_rows(cx) {
            return;
        }
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        self.last_change = Some(Change::DeleteRows { count: rows.len() });
        self.staged.toggle_deleted(&rows);
        self.sync_table(cx);
    }

    pub(super) fn clear_cells(
        &mut self,
        _: &ClearCells,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        let (cells, rows, columns) = match self.take_count() {
            Some(count) => (self.cells_from_cursor(1, count, cx), 1, count),
            None => {
                let table = self.table.read(cx);
                let (rows, columns) = table.selection_size().unwrap_or((1, 1));
                (table.selected_cells(), rows, columns)
            }
        };
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        self.clear(cells, cx);
        self.last_change = Some(Change::Clear { rows, columns });
    }

    fn clear(&mut self, cells: Vec<(usize, usize)>, cx: &mut Context<Self>) {
        let (editable, refusal) = self.editable_cells(cells, cx);
        let mut cleared = Vec::new();
        let mut not_nullable = None;
        let editable_count = editable.len();
        for (row, column) in editable {
            let is_new = self.staged.is_inserted(row);
            let details = self.column_details.get(column).and_then(Option::as_ref);
            if !is_new && details.is_some_and(|details| !details.is_nullable) {
                not_nullable = self.columns.get(column).cloned();
            } else {
                cleared.push((row, column, (!is_new).then_some(None)));
            }
        }
        self.stage_cells(cleared, cx);
        match not_nullable {
            Some(column) => {
                self.report_error(&anyhow::anyhow!("{column} can't be NULL"), cx);
            }
            None => self.report_refused(editable_count, refusal, cx),
        }
    }

    /// Splits off the cells that can't be edited, with the reason for one of them.
    pub(super) fn editable_cells(
        &self,
        cells: Vec<(usize, usize)>,
        cx: &Context<Self>,
    ) -> (Vec<(usize, usize)>, Option<Refusal>) {
        let mut editable = Vec::new();
        let mut refusal: Option<Refusal> = None;
        for (row, column) in cells {
            match self.ensure_cell_editable(row, column, cx) {
                Ok(()) => editable.push((row, column)),
                Err(error) => {
                    let count = refusal.map_or(0, |refusal| refusal.count);
                    refusal = Some(Refusal {
                        count: count + 1,
                        reason: error,
                    });
                }
            }
        }
        (editable, refusal)
    }

    /// Says that cells were left as they are, or why nothing could be changed at all.
    pub(super) fn report_refused(
        &mut self,
        changed: usize,
        refusal: Option<Refusal>,
        cx: &mut Context<Self>,
    ) {
        let Some(refusal) = refusal else {
            return;
        };
        if changed == 0 {
            self.report_error(&refusal.reason.context("can't edit this cell"), cx);
        } else {
            let noun = if changed == 1 { "cell" } else { "cells" };
            let count = refusal.count;
            self.report(format!("Set {changed} {noun}; {count} can't be edited"), cx);
        }
    }

    pub(super) fn increment_cell(
        &mut self,
        _: &IncrementCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = self.take_count().unwrap_or(1) as i128;
        self.add_to_cell(delta, window, cx);
    }

    pub(super) fn decrement_cell(
        &mut self,
        _: &DecrementCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = -(self.take_count().unwrap_or(1) as i128);
        self.add_to_cell(delta, window, cx);
    }

    fn add_to_cell(&mut self, delta: i128, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        let Some((row, column)) = self.table.read(cx).focused_cell() else {
            return;
        };
        if let Err(error) = self.ensure_cell_editable(row, column, cx) {
            self.report_error(&error.context("can't edit this cell"), cx);
            return;
        }
        let sum = self
            .current_value(row, column)
            .flatten()
            .and_then(|text| add_to_decimal(&text, delta));
        match sum {
            Some(sum) => {
                self.last_change = Some(Change::Increment { delta });
                self.stage_value(row, column, Some(sum), cx);
            }
            None => self.report(
                "Only whole and decimal numbers can be changed like this",
                cx,
            ),
        }
    }

    pub(super) fn edit_first_cell(
        &mut self,
        _: &EditFirstCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns = 0..self.columns.len();
        self.edit_in_row(columns, EditStart::Value(Caret::Start), window, cx);
    }

    pub(super) fn edit_last_cell(
        &mut self,
        _: &EditLastCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns = (0..self.columns.len()).rev();
        self.edit_in_row(columns, EditStart::Value(Caret::End), window, cx);
    }

    pub(super) fn replace_row(
        &mut self,
        _: &ReplaceRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns = 0..self.columns.len();
        self.edit_in_row(columns, EditStart::Empty, window, cx);
    }

    /// Edits the first of `columns` whose cell in the row of the cursor can be edited.
    fn edit_in_row(
        &mut self,
        mut columns: impl Iterator<Item = usize>,
        start: EditStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((row, focused)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let column = columns
            .find(|&column| self.ensure_cell_editable(row, column, cx).is_ok())
            // Editing the focused cell instead says why none can be edited.
            .unwrap_or(focused);
        self.start_editing(row, column, start, window, cx);
    }

    pub(super) fn open_row(&mut self, _: &OpenRow, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        if !self.can_change_rows(cx) {
            return;
        }
        self.insert_row(InsertedValues::new(), 0, window, cx);
        let Some((row, _)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let generated = self
            .duplicable
            .as_ref()
            .map_or(&[][..], |duplicable| &duplicable.generated);
        let column = (0..self.columns.len()).find(|column| {
            !generated.contains(column) && self.ensure_cell_editable(row, *column, cx).is_ok()
        });
        if let Some(column) = column {
            self.edit_new_row(row, column, window, cx);
        }
    }

    pub(super) fn repeat_last_change(
        &mut self,
        _: &RepeatLastChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        let count = self.take_count();
        if self.is_occupied(cx) {
            return;
        }
        let Some(change) = self.last_change.clone() else {
            return;
        };
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        match change {
            Change::Replace {
                value,
                rows,
                columns,
            } => {
                let cells = self.cells_from_cursor(rows, count.unwrap_or(columns), cx);
                let (editable, refusal) = self.editable_cells(cells, cx);
                let changed = editable.len();
                let cells = editable
                    .into_iter()
                    .map(|(row, column)| (row, column, Some(value.clone())))
                    .collect();
                self.stage_cells(cells, cx);
                self.report_refused(changed, refusal, cx);
            }
            Change::Clear { rows, columns } => {
                let cells = self.cells_from_cursor(rows, count.unwrap_or(columns), cx);
                self.clear(cells, cx);
            }
            Change::DeleteRows { count: rows } => {
                let rows = self.rows_from_cursor(count.unwrap_or(rows), cx);
                self.toggle_deleted_rows(rows, cx);
            }
            Change::Increment { delta } => {
                let delta = count.map_or(delta, |count| delta.signum() * count as i128);
                self.add_to_cell(delta, window, cx);
            }
            Change::Paste { clipping, times } => {
                self.apply_clipping(clipping, count.unwrap_or(times), window, cx);
            }
        }
    }
}

/// Cells that a command couldn't change.
pub(super) struct Refusal {
    count: usize,
    reason: anyhow::Error,
}

/// Adds to a whole or decimal number in its text, keeping the number of decimals. `None` if the
/// text is no such number or is too large.
fn add_to_decimal(text: &str, delta: i128) -> Option<String> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => (-1, digits),
        None => (1, text),
    };
    let (whole, decimals) = match digits.split_once('.') {
        Some((whole, decimals)) if !decimals.is_empty() => (whole, decimals),
        Some(_) => return None,
        None => (digits, ""),
    };
    let is_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !is_digits(whole) || !is_digits(decimals) {
        return None;
    }
    let width = decimals.len();
    let scale = 10_i128.checked_pow(u32::try_from(width).ok()?)?;
    let magnitude: i128 = format!("{whole}{decimals}").parse().ok()?;
    let sum = (sign * magnitude).checked_add(delta.checked_mul(scale)?)?;
    let sign = if sum < 0 { "-" } else { "" };
    let whole = sum.unsigned_abs() / scale.unsigned_abs();
    let decimals = sum.unsigned_abs() % scale.unsigned_abs();
    Some(if width == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{decimals:0width$}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_to_decimal() {
        let add = |text: &str, delta| add_to_decimal(text, delta);
        assert_eq!(add("9", 1).as_deref(), Some("10"));
        assert_eq!(add("1", -3).as_deref(), Some("-2"));
        assert_eq!(add("-0.50", 1).as_deref(), Some("0.50"));
        assert_eq!(add("0.10", -1).as_deref(), Some("-0.90"));
        assert_eq!(
            add("12345678901234567890.000000001", 1).as_deref(),
            Some("12345678901234567891.000000001")
        );
        for text in ["", "-", "1.", ".5", "1e3", "+1", " 1", "abc", "1.2.3"] {
            assert_eq!(add(text, 1), None, "{text}");
        }
        assert_eq!(add(&i128::MAX.to_string(), 1), None);
    }
}
