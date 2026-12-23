//! Changes rows in the grid, without writing anything to the database.

use anyhow::Context as _;
use database_client::ensure_rows_editable;
use gpui::{Context, PromptLevel, SharedString, Window};
use gpui_tokio::Tokio;
use tabular_data_preview::{Highlight, Highlights, types::TableCell};
use ui::table_row::TableRow;
use util::ResultExt as _;
use workspace::{item::ItemEvent, searchable::SearchEvent};

use super::{ResultsView, cell_text, vim::Mode};
use crate::{
    DiscardChanges, DuplicateRow, NewRow, RedoChange, UndoChange,
    staged_changes::{InsertedValues, StagedChanges, Value},
};

const UNSET_CELL_TEXT: &str = "DEFAULT";

impl ResultsView {
    pub(super) fn stage_value(
        &mut self,
        row: usize,
        column: usize,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        self.stage_cells(vec![(row, column, Some(value))], cx);
    }

    /// Stages the values as one step that can be undone, and returns whether that changed
    /// anything. `None` returns a cell to how the result or an empty new row has it.
    pub(super) fn stage_cells(
        &mut self,
        values: Vec<(usize, usize, Option<Value>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let originals = values
            .iter()
            .map(|(row, column, _)| {
                self.rows
                    .get(*row)
                    .and_then(|cells| cells.get(*column))
                    .map(|cell| cell.as_ref().map(|text| text.to_string()))
            })
            .collect::<Vec<_>>();
        let is_changed = self.staged.set_cells(
            values
                .into_iter()
                .zip(&originals)
                .map(|((row, column, value), original)| (row, column, value, original.as_ref())),
        );
        self.sync_table(cx);
        is_changed
    }

    /// Returns whether rows can be added and removed, and says why if not.
    pub(super) fn can_change_rows(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_occupied(cx) {
            return false;
        }
        let editable = self.ensure_writable(cx).and_then(|()| {
            ensure_rows_editable(self.connection.kind, self.statement(), &self.columns)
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
        self.finish_cell_input(window, cx);
        if self.can_change_rows(cx) {
            self.insert_row(InsertedValues::new(), 0, window, cx);
        }
    }

    pub(super) fn insert_row(
        &mut self,
        values: InsertedValues,
        focused_column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != Mode::Normal {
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
        self.finish_cell_input(window, cx);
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
        let statement = self.statement().to_string();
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

    pub(super) fn undo_change(
        &mut self,
        _: &UndoChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        let count = self.take_count().unwrap_or(1);
        if self.is_occupied(cx) {
            return;
        }
        if (0..count).take_while(|_| self.staged.undo()).count() > 0 {
            self.sync_table(cx);
        } else {
            self.report("Nothing to undo", cx);
        }
    }

    pub(super) fn redo_change(
        &mut self,
        _: &RedoChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        let count = self.take_count().unwrap_or(1);
        if self.is_occupied(cx) {
            return;
        }
        if (0..count).take_while(|_| self.staged.redo()).count() > 0 {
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
        self.finish_cell_input(window, cx);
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
        cx.emit(SearchEvent::MatchesInvalidated);
        cx.notify();
    }
}
