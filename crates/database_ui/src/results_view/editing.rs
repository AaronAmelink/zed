//! Edits cells, in place or in a window.

use anyhow::{Context as _, Result};
use database_client::{DatabaseKind, ensure_editable, ensure_rows_editable};
use gpui::{AppContext as _, Context, Entity, Focusable as _, SharedString, Subscription, Window};
use util::ResultExt as _;

use super::{
    ResultsView,
    cell_input::{Caret, CellInput, CellInputEvent, Movement},
    vim::{Change, Mode},
};
use crate::{
    EditCell, EditCellAtEnd, EditCellAtStart, EditCellInWindow, ReplaceCell, SaveNull,
    cell_editor::{CellEditor, CellValue},
    staged_changes::Value,
};

/// Longer values are easier to edit in a window than in a cell.
const MAX_CHARACTERS_IN_CELL: usize = 500;

pub(crate) struct ActiveCellInput {
    input: Entity<CellInput>,
    row: usize,
    column: usize,
    scope: InputScope,
    _subscription: Subscription,
}

/// What the value typed into one cell is for.
struct InputScope {
    /// The cells that get the value.
    targets: Vec<(usize, usize)>,
    /// The extent of what was selected, for repeating the change.
    rows: usize,
    columns: usize,
    /// How many of the selected cells can't be edited.
    refused: usize,
    /// Set for the first value of a row that was just added, which is one change with it.
    is_new_row: bool,
}

impl InputScope {
    fn cell(row: usize, column: usize) -> Self {
        Self {
            targets: vec![(row, column)],
            rows: 1,
            columns: 1,
            refused: 0,
            is_new_row: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EditStart {
    /// With the value of the cell, and the cursor as given.
    Value(Caret),
    /// Empty, to type a new value.
    Empty,
}

impl ResultsView {
    pub(super) fn edit_cell(&mut self, _: &EditCell, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_focused_cell(EditStart::Value(Caret::SelectAll), window, cx);
    }

    pub(super) fn edit_cell_at_start(
        &mut self,
        _: &EditCellAtStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_focused_cell(EditStart::Value(Caret::Start), window, cx);
    }

    pub(super) fn edit_cell_at_end(
        &mut self,
        _: &EditCellAtEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_focused_cell(EditStart::Value(Caret::End), window, cx);
    }

    pub(super) fn replace_cell(
        &mut self,
        _: &ReplaceCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode == Mode::Normal {
            self.edit_focused_cell(EditStart::Empty, window, cx);
        } else {
            self.replace_selection(window, cx);
        }
    }

    /// Types one value for every selected cell, in the cell of the cursor.
    fn replace_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        let table = self.table.read(cx);
        let cells = table.selected_cells();
        let focused = table.focused_cell();
        let (rows, columns) = table.selection_size().unwrap_or((1, 1));
        self.leave_visual_mode(cx);
        let (targets, refusal) = self.editable_cells(cells, cx);
        let anchor = focused
            .filter(|cell| targets.contains(cell))
            .or_else(|| targets.first().copied());
        let Some((row, column)) = anchor else {
            self.report_refused(0, refusal, cx);
            return;
        };
        let scope = InputScope {
            refused: rows * columns - targets.len(),
            targets,
            rows,
            columns,
            is_new_row: false,
        };
        self.open_input(row, column, EditStart::Empty, scope, window, cx);
    }

    /// Types the first value of a new row, to be undone along with the row.
    pub(super) fn edit_new_row(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = InputScope {
            is_new_row: true,
            ..InputScope::cell(row, column)
        };
        self.open_input(row, column, EditStart::Empty, scope, window, cx);
    }

    pub(super) fn edit_cell_in_window(
        &mut self,
        _: &EditCellInWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        if let Some((row, column)) = self.table.read(cx).focused_cell()
            && self.can_edit_cell(row, column, cx)
        {
            self.ask_in_window(row, column, window, cx);
        }
    }

    fn edit_focused_cell(&mut self, start: EditStart, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((row, column)) = self.table.read(cx).focused_cell() {
            self.start_editing(row, column, start, window, cx);
        }
    }

    /// Returns whether the cell can be edited, and says why if not.
    fn can_edit_cell(&mut self, row: usize, column: usize, cx: &mut Context<Self>) -> bool {
        match self.ensure_cell_editable(row, column, cx) {
            Ok(()) => true,
            Err(error) => {
                self.report_error(&error.context("can't edit this cell"), cx);
                false
            }
        }
    }

    pub(super) fn ensure_cell_editable(
        &self,
        row: usize,
        column: usize,
        cx: &Context<Self>,
    ) -> Result<()> {
        self.ensure_writable(cx)?;
        anyhow::ensure!(
            !self.staged.is_deleted(row),
            "the row is staged for deletion; restore it first"
        );
        let kind = self.connection.kind;
        // A new document may be given the `_id` that an existing one can't change.
        let is_new_id = kind == DatabaseKind::Mongo
            && self.staged.is_inserted(row)
            && self.columns.get(column).is_some_and(|name| name == "_id");
        if is_new_id {
            ensure_rows_editable(kind, self.statement(), &self.columns)
        } else {
            ensure_editable(kind, self.statement(), &self.columns, column)
        }
    }

    pub(super) fn start_editing(
        &mut self,
        row: usize,
        column: usize,
        start: EditStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_input(
            row,
            column,
            start,
            InputScope::cell(row, column),
            window,
            cx,
        );
    }

    fn open_input(
        &mut self,
        row: usize,
        column: usize,
        start: EditStart,
        scope: InputScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx)
            || column >= self.columns.len()
            || !self.can_edit_cell(row, column, cx)
        {
            return;
        }
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        self.table
            .update(cx, |table, cx| table.select_cell(row, column, window, cx));

        let current = self.current_value(row, column);
        let text = match start {
            EditStart::Value(_) => current.clone().flatten().unwrap_or_default(),
            EditStart::Empty => String::new(),
        };
        let details = self.column_details.get(column).and_then(Option::as_ref);
        let choices =
            details.and_then(|details| Some((details.choices.clone()?, details.is_nullable)));
        let needs_window =
            text.contains(['\n', '\r']) || text.chars().nth(MAX_CHARACTERS_IN_CELL).is_some();
        if choices.is_none() && needs_window {
            self.ask_in_window(row, column, window, cx);
            return;
        }

        let input = cx.new(|cx| match choices {
            Some((choices, is_nullable)) => {
                CellInput::choice(choices, is_nullable, current, window, cx)
            }
            None => {
                let placeholder = match &current {
                    None => "DEFAULT",
                    Some(None) => "NULL",
                    Some(Some(_)) => "",
                };
                let caret = match start {
                    EditStart::Value(caret) => caret,
                    EditStart::Empty => Caret::End,
                };
                CellInput::text(text, placeholder, caret, window, cx)
            }
        });
        let subscription = cx.subscribe_in(&input, window, Self::handle_cell_input_event);
        self.table.update(cx, |table, cx| {
            table.set_embedded_cell(Some((row, column, input.clone().into())), window, cx);
        });
        window.focus(&input.focus_handle(cx), cx);
        self.cell_input = Some(ActiveCellInput {
            input,
            row,
            column,
            scope,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn handle_cell_input_event(
        &mut self,
        input: &Entity<CellInput>,
        event: &CellInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let CellInputEvent::Finished { value, movement } = event;
        let Some(active) = self.cell_input.take_if(|active| active.input == *input) else {
            return;
        };
        let (row, column) = (active.row, active.column);
        let is_new_row = active.scope.is_new_row;
        let is_single_cell = active.scope.targets.len() == 1;
        self.close_cell_input(active, value.clone(), window, cx);
        if let Some(movement) = *movement
            && is_single_cell
            && let Some((row, column)) = self.neighboring_editable_cell(row, column, movement, cx)
        {
            // Filling in a new row cell by cell is still one change with adding it.
            let scope = InputScope {
                is_new_row,
                ..InputScope::cell(row, column)
            };
            let start = EditStart::Value(Caret::SelectAll);
            self.open_input(row, column, start, scope, window, cx);
        }
    }

    /// Stages what was typed into the cell that is being edited, if there is one.
    pub(super) fn finish_cell_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = self.cell_input.take() {
            let value = active.input.read(cx).edited_value(cx);
            self.close_cell_input(active, value, window, cx);
        }
    }

    fn close_cell_input(
        &mut self,
        active: ActiveCellInput,
        value: Option<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The focus stays where it went if the input was left for something else.
        let had_focus = active.input.focus_handle(cx).is_focused(window);
        self.table.update(cx, |table, cx| {
            table.set_embedded_cell(None, window, cx);
        });
        if had_focus {
            window.focus(&self.table.focus_handle(cx), cx);
        }
        if let Some(value) = value {
            self.stage_typed_value(active.scope, value, cx);
        }
        cx.notify();
    }

    fn stage_typed_value(&mut self, scope: InputScope, value: Value, cx: &mut Context<Self>) {
        self.last_change = Some(Change::Replace {
            value: value.clone(),
            rows: scope.rows,
            columns: scope.columns,
        });
        let changed = scope.targets.len();
        let cells = scope
            .targets
            .into_iter()
            .map(|(row, column)| (row, column, Some(value.clone())))
            .collect();
        if self.stage_cells(cells, cx) && scope.is_new_row {
            self.staged.merge_last_steps();
        }
        if scope.refused > 0 {
            let noun = if changed == 1 { "cell" } else { "cells" };
            let refused = scope.refused;
            self.report(
                format!("Set {changed} {noun}; {refused} can't be edited"),
                cx,
            );
        }
    }

    /// The nearest cell that can be edited before or after this one, row by row as shown.
    fn neighboring_editable_cell(
        &self,
        row: usize,
        column: usize,
        movement: Movement,
        cx: &Context<Self>,
    ) -> Option<(usize, usize)> {
        let rows = self.table.read(cx).visible_rows();
        let column_count = self.columns.len();
        let position = rows.iter().position(|&shown| shown == row)? * column_count + column;
        let cell_at =
            |position: usize| Some((*rows.get(position / column_count)?, position % column_count));
        let is_editable =
            |&(row, column): &(usize, usize)| self.ensure_cell_editable(row, column, cx).is_ok();
        match movement {
            Movement::Next => (position + 1..rows.len() * column_count)
                .filter_map(cell_at)
                .find(is_editable),
            Movement::Previous => (0..position).rev().filter_map(cell_at).find(is_editable),
        }
    }

    fn ask_in_window(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(column_name) = self.columns.get(column) else {
            return;
        };
        let title = SharedString::from(format!("Edit {column_name}"));
        let current = self.current_value(row, column).flatten();
        let workspace = self.workspace.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let text = current.clone().unwrap_or_default();
            let answer = CellEditor::ask(&workspace, title, text, cx)
                .await
                .context("opening the cell editor")
                .log_err()
                .flatten();
            this.update(cx, |this, cx| {
                this.task = None;
                let value = match answer {
                    // The editor turns every line ending into a plain newline.
                    Some(CellValue::Text(text))
                        if current.as_ref().is_some_and(|text| text.contains("\r\n")) =>
                    {
                        Some(text.replace('\n', "\r\n"))
                    }
                    Some(CellValue::Text(text)) => Some(text),
                    Some(CellValue::Null) => None,
                    None => return,
                };
                this.stage_value(row, column, value, cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    /// Stages a null in the focused cell, or in every selected one.
    pub(super) fn set_null(&mut self, _: &SaveNull, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        let cells = self.table.read(cx).selected_cells();
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        let (editable, refusal) = self.editable_cells(cells, cx);
        let changed = editable.len();
        let cells = editable
            .into_iter()
            .map(|(row, column)| (row, column, Some(None)))
            .collect();
        self.stage_cells(cells, cx);
        self.report_refused(changed, refusal, cx);
    }
}
