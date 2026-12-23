//! Writes the staged changes to the database after they have been reviewed.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, anyhow, bail};
use database_client::{AppliedCell, AppliedRow, RowChange};
use futures::channel::oneshot;
use gpui::{AsyncWindowContext, Context, SharedString, Task, WeakEntity, Window};
use gpui_tokio::Tokio;
use tabular_data_preview::Highlights;
use workspace::item::ItemEvent;

use super::{ResultsStatus, ResultsView, cell_text};
use crate::{
    change_review::{ChangeReview, WriteWarning},
    connection_store::connection_color,
    staged_changes::StagedChanges,
};

const NOT_SAVED: &str = "the changes were not saved and are still staged";

impl ResultsView {
    pub(super) fn save_action(
        &mut self,
        _: &workspace::Save,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only panes wait for the outcome, which the status bar shows as well.
        drop(self.begin_save(window, cx));
    }

    /// Shows the statements for review, and applies them if confirmed. The returned task fails
    /// if nothing was written, which keeps a pane from closing the results.
    pub(super) fn begin_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.finish_cell_input(window, cx);
        if self.staged.is_empty() {
            self.report("No changes to save", cx);
            return Task::ready(Ok(()));
        }
        if self.is_occupied(cx) {
            return Task::ready(Err(anyhow!(NOT_SAVED)));
        }
        let (sender, outcome) = oneshot::channel();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let saved = Self::review_and_apply(&this, cx).await;
            let outcome = this.update(cx, |this, cx| {
                this.task = None;
                this.release_session(cx);
                match saved {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        this.report("Not saved", cx);
                        Err(anyhow!(NOT_SAVED))
                    }
                    Err(error) => {
                        this.report_error(&error, cx);
                        Err(error)
                    }
                }
            });
            if sender.send(outcome.and_then(|outcome| outcome)).is_err() {
                log::debug!("nothing waited for the changes to be saved");
            }
        }));
        cx.notify();
        cx.spawn(async move |_, _| outcome.await.context(NOT_SAVED)?)
    }

    /// Returns whether the changes were applied, which they aren't if the review is dismissed.
    async fn review_and_apply(
        this: &WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        let (targets, changes, statements) = this.update(cx, |this, cx| {
            this.ensure_writable(cx)?;
            let (targets, changes): (Vec<usize>, Vec<RowChange>) = this
                .staged
                .row_changes(|row| {
                    let document_id = this.document_ids.get(row).cloned().flatten();
                    (this.original_row(row), document_id)
                })
                .into_iter()
                .unzip();
            let session = this.connection.session.session.clone();
            this.claim_session(session.clone(), "Preparing the changes…", cx)?;
            let client = this.connection.client.clone();
            let statement = this.statement().to_string();
            let columns = this.columns.clone();
            let statements = Tokio::spawn_result(cx, {
                let changes = changes.clone();
                async move {
                    client
                        .change_statements(&session, &statement, &columns, &changes)
                        .await
                }
            });
            anyhow::Ok((targets, changes, statements))
        })??;
        let statements = statements.await?;

        let (workspace, warning) = this.update(cx, |this, cx| {
            this.release_session(cx);
            this.status = ResultsStatus::Idle;
            let safeguards = this.connection.safeguards;
            let warning = safeguards.confirm_writes.then(|| WriteWarning {
                connection: this.connection.id.name.clone(),
                color: safeguards.color.map(|color| connection_color(color, cx)),
            });
            (this.workspace.clone(), warning)
        })?;
        if !ChangeReview::ask(&workspace, statements, warning, cx).await {
            return Ok(false);
        }

        let applied = this.update(cx, |this, cx| {
            this.ensure_writable(cx)?;
            let session = this.connection.session.session.clone();
            this.claim_session(session.clone(), "Saving…", cx)?;
            let client = this.connection.client.clone();
            let statement = this.statement().to_string();
            let columns = this.columns.clone();
            anyhow::Ok(Tokio::spawn_result(cx, {
                let changes = changes.clone();
                async move {
                    client
                        .apply_changes(&session, &statement, &columns, &changes)
                        .await
                }
            }))
        })??;
        let applied = applied.await?;
        if applied.len() != changes.len() {
            bail!("the changes were saved, but the database didn't report what became of them");
        }
        this.update(cx, |this, cx| {
            this.show_saved(targets, changes, applied, cx)
        })?;
        Ok(true)
    }

    fn show_saved(
        &mut self,
        targets: Vec<usize>,
        changes: Vec<RowChange>,
        applied: Vec<AppliedRow>,
        cx: &mut Context<Self>,
    ) {
        let change_count = changes.len();
        let mut deleted = BTreeSet::new();
        let mut written_rows = Vec::new();
        let mut unread_rows = 0;
        for ((row, change), applied) in targets.into_iter().zip(changes).zip(applied) {
            let (values, is_insert) = match change {
                RowChange::Delete { .. } => {
                    deleted.insert(row);
                    continue;
                }
                RowChange::Update { values, .. } => (values, false),
                RowChange::Insert { values } => (values, true),
            };
            if is_insert {
                // Inserts are last and in order, so each one is the next row.
                self.rows.push(vec![None; self.columns.len()]);
                if applied.document_id.is_some() || !self.document_ids.is_empty() {
                    self.document_ids.resize(row, None);
                    self.document_ids.push(applied.document_id.clone());
                }
            } else if applied.document_id.is_some()
                && let Some(document_id) = self.document_ids.get_mut(row)
            {
                *document_id = applied.document_id.clone();
            }
            let Some(cells) = self.rows.get_mut(row) else {
                continue;
            };
            match applied.cells {
                Some(stored) => {
                    for (cell, stored) in cells.iter_mut().zip(stored) {
                        match stored {
                            AppliedCell::Stored(value) => *cell = value.map(SharedString::from),
                            AppliedCell::Computed => {}
                        }
                    }
                }
                None => {
                    unread_rows += 1;
                    for (column, value) in values {
                        if let Some(cell) = cells.get_mut(column) {
                            *cell = value.map(SharedString::from);
                        }
                    }
                }
            }
            written_rows.push(row);
        }

        let texts = written_rows
            .into_iter()
            .filter_map(|row| Some((row, self.rows.get(row)?)))
            .flat_map(|(row, cells)| {
                cells
                    .iter()
                    .enumerate()
                    .map(move |(column, cell)| (row, column, cell_text(cell)))
            })
            .collect::<Vec<_>>();
        for &row in deleted.iter().rev() {
            if row < self.rows.len() {
                self.rows.remove(row);
            }
            if row < self.document_ids.len() {
                self.document_ids.remove(row);
            }
        }
        self.table.update(cx, |table, cx| {
            table.set_cell_texts(texts, cx);
            table.set_highlights(Highlights::default(), cx);
            table.settle_trailing_rows();
            table.remove_rows(&deleted, cx);
        });
        self.staged = StagedChanges::new(self.rows.len());
        self.shown_edits.clear();

        let noun = if change_count == 1 {
            "change"
        } else {
            "changes"
        };
        let mut message = format!("Saved {change_count} {noun}");
        if unread_rows > 0 {
            message.push_str("; run the query again to see values that the database filled in");
        }
        self.report(message, cx);
        cx.emit(ItemEvent::UpdateTab);
    }
}
