//! Changes rows in the grid, without writing anything to the database.

use anyhow::{Context as _, Result};
use database_client::{DatabaseKind, ensure_editable, ensure_rows_editable};
use gpui::{Context, PromptLevel, SharedString, Window};
use gpui_tokio::Tokio;
use tabular_data_preview::{Highlight, Highlights, types::TableCell};
use ui::table_row::TableRow;
use util::ResultExt as _;
use workspace::item::ItemEvent;

use super::{ResultsView, cell_text};
use crate::{
    DeleteRows, DiscardChanges, DuplicateRow, EditCell, NewRow, RedoChange, UndoChange,
    cell_editor::{CellEditor, CellValue},
    staged_changes::{InsertedValues, StagedChanges, Value},
};

const UNSET_CELL_TEXT: &str = "DEFAULT";

impl ResultsView {
    pub(super) fn edit_cell(&mut self, _: &EditCell, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_occupied(cx) {
            return;
        }
        let Some((row, column)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let Some(column_name) = self.columns.get(column) else {
            return;
        };
        if let Err(error) = self.ensure_cell_editable(row, column, cx) {
            self.report_error(&error.context("can't edit this cell"), cx);
            return;
        }

        let title = SharedString::from(format!("Edit {column_name}"));
        let current = self.current_value(row, column).flatten();
        let workspace = self.workspace.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let text = current.clone().unwrap_or_default();
            let answer = CellEditor::ask(&workspace, title, text, cx)
                .await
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

    fn ensure_cell_editable(&self, row: usize, column: usize, cx: &Context<Self>) -> Result<()> {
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
            ensure_rows_editable(kind, &self.statement, &self.columns)
        } else {
            ensure_editable(kind, &self.statement, &self.columns, column)
        }
    }

    fn stage_value(&mut self, row: usize, column: usize, value: Value, cx: &mut Context<Self>) {
        let original = self
            .rows
            .get(row)
            .and_then(|cells| cells.get(column))
            .map(|cell| cell.as_ref().map(|text| text.to_string()));
        self.staged.set_cell(row, column, value, original.as_ref());
        self.sync_table(cx);
    }

    /// Returns whether rows can be added and removed, and says why if not.
    fn can_change_rows(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_occupied(cx) {
            return false;
        }
        let editable = self.ensure_writable(cx).and_then(|()| {
            ensure_rows_editable(self.connection.kind, &self.statement, &self.columns)
        });
        match editable {
            Ok(()) => true,
            Err(error) => {
                self.report_error(&error.context("can't change the rows of this result"), cx);
                false
            }
        }
    }

    pub(super) fn new_row(&mut self, _: &NewRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_change_rows(cx) {
            self.insert_row(InsertedValues::new(), 0, window, cx);
        }
    }

    fn insert_row(
        &mut self,
        values: InsertedValues,
        focused_column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_visual_mode {
            self.leave_visual_mode(cx);
        }
        let row = self.staged.insert(values);
        self.sync_table(cx);
        self.table.update(cx, |table, cx| {
            table.select_cell(row, focused_column, window, cx);
        });
    }

    /// The copy leaves out the primary key, and the cursor goes there so that it can be filled
    /// in unless the database generates it.
    pub(super) fn duplicate_row(
        &mut self,
        _: &DuplicateRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_change_rows(cx) {
            return;
        }
        let Some((row, _)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let session = self.connection.session.session.clone();
        if let Err(error) = self.claim_session(session.clone(), "Copying the row…", cx) {
            self.report_error(&error, cx);
            return;
        }
        let client = self.connection.client.clone();
        let statement = self.statement.clone();
        let columns = self.columns.clone();
        let duplicable = Tokio::spawn_result(cx, async move {
            client
                .duplicable_columns(&session, &statement, &columns)
                .await
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let duplicable = duplicable.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                this.release_session(cx);
                let duplicable = match duplicable.context("can't copy this row") {
                    Ok(duplicable) => duplicable,
                    Err(error) => return this.report_error(&error, cx),
                };
                let values = duplicable
                    .copied
                    .iter()
                    .filter_map(|&column| Some((column, this.current_value(row, column)?)))
                    .collect();
                let focused_column = duplicable.key.first().copied().unwrap_or(0);
                this.status = super::ResultsStatus::Idle;
                this.insert_row(values, focused_column, window, cx);
            })
            .log_err();
        }));
    }

    pub(super) fn delete_rows(&mut self, _: &DeleteRows, _: &mut Window, cx: &mut Context<Self>) {
        if !self.can_change_rows(cx) {
            return;
        }
        let table = self.table.read(cx);
        let rows = if self.is_visual_mode {
            table.selected_rows()
        } else {
            table
                .focused_cell()
                .map(|(row, _)| row)
                .into_iter()
                .collect()
        };
        if self.is_visual_mode {
            self.leave_visual_mode(cx);
        }
        self.staged.toggle_deleted(&rows);
        self.sync_table(cx);
    }

    pub(super) fn undo_change(&mut self, _: &UndoChange, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_occupied(cx) {
            return;
        }
        if self.staged.undo() {
            self.sync_table(cx);
        } else {
            self.report("Nothing to undo", cx);
        }
    }

    pub(super) fn redo_change(&mut self, _: &RedoChange, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_occupied(cx) {
            return;
        }
        if self.staged.redo() {
            self.sync_table(cx);
        } else {
            self.report("Nothing to redo", cx);
        }
    }

    pub(super) fn discard_changes(
        &mut self,
        _: &DiscardChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_occupied(cx) || self.staged.is_empty() {
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Discard all unsaved changes?",
            None,
            &["Cancel", "Discard"],
            cx,
        );
        self.task = Some(cx.spawn(async move |this, cx| {
            let is_confirmed = answer.await == Ok(1);
            this.update(cx, |this, cx| {
                this.task = None;
                if is_confirmed {
                    this.discard_staged(cx);
                }
            })
            .log_err();
        }));
    }

    pub(super) fn discard_staged(&mut self, cx: &mut Context<Self>) {
        self.staged = StagedChanges::new(self.rows.len());
        self.status = super::ResultsStatus::Idle;
        self.sync_table(cx);
    }

    /// Makes the grid show the rows with the staged changes, and marks those.
    pub(super) fn sync_table(&mut self, cx: &mut Context<Self>) {
        let edited = self.staged.edited_cells().collect();
        let texts = self
            .shown_edits
            .union(&edited)
            .filter_map(|&(row, column)| {
                let text = self.current_value(row, column)?;
                Some((row, column, cell_text(&text.map(SharedString::from))))
            })
            .collect::<Vec<_>>();
        self.shown_edits = edited;

        let mut highlights = Highlights::default();
        for &cell in &self.shown_edits {
            highlights.cells.insert(cell, Highlight::Modified);
        }
        for row in self.staged.deleted_rows() {
            highlights.rows.insert(row, Highlight::Deleted);
        }
        let column_count = self.columns.len();
        let inserted = self
            .staged
            .inserted_rows()
            .enumerate()
            .map(|(position, values)| {
                let row = self.rows.len() + position;
                highlights.rows.insert(row, Highlight::Created);
                let cells = (0..column_count)
                    .map(|column| {
                        let text = match values.get(&column) {
                            Some(value) => cell_text(&value.clone().map(SharedString::from)),
                            None => {
                                highlights
                                    .cells
                                    .insert((row, column), Highlight::Placeholder);
                                UNSET_CELL_TEXT.into()
                            }
                        };
                        TableCell::Generated(text)
                    })
                    .collect();
                TableRow::from_vec(cells, column_count)
            })
            .collect();

        self.table.update(cx, |table, cx| {
            table.set_trailing_rows(inserted, cx);
            table.set_cell_texts(texts, cx);
            table.set_highlights(highlights, cx);
        });
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }
}
