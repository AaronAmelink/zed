//! Runs the statement of a truncated result again with a higher row limit.

use std::{sync::Arc, time::Instant};

use database_client::{MAX_QUERY_ROWS, QueryOutput, QuerySession, can_rerun};
use gpui::{Context, PromptLevel, Window};
use gpui_tokio::Tokio;
use util::ResultExt as _;
use workspace::searchable::SearchEvent;

use super::{
    ResultsStatus, ResultsView, filtering::RowFilter, shared_rows, summary, table_contents,
    table_rows,
};
use crate::{
    LoadMoreRows, RefreshResults,
    query_history::{self, failed_outcome},
    staged_changes::StagedChanges,
};

/// How to run the statement of the results again.
pub(super) struct Reload {
    pub(super) row_limit: usize,
    pub(super) filter: Option<RowFilter>,
    /// What the status bar says meanwhile.
    pub(super) activity: &'static str,
}

impl ResultsView {
    fn load_more_obstacle(&self) -> Option<&'static str> {
        if !self.truncated {
            Some("All rows of this result are loaded")
        } else if !can_rerun(self.connection.kind, self.statement()) {
            Some("Only a single statement that just reads can be run again for more rows")
        } else if self.is_size_limited {
            Some("The result reached the size limit, so no more rows can be loaded")
        } else if !self.staged.is_empty() {
            Some("Save or discard the unsaved changes before loading more rows")
        } else {
            None
        }
    }

    pub(super) fn can_load_more(&self) -> bool {
        self.task.is_none() && self.load_more_obstacle().is_none()
    }

    pub(super) fn load_more(
        &mut self,
        _: &LoadMoreRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        if let Some(obstacle) = self.load_more_obstacle() {
            self.report(obstacle, cx);
            return;
        }
        let reload = Reload {
            row_limit: self.row_limit + MAX_QUERY_ROWS,
            filter: self.filter.clone(),
            activity: "Loading more rows…",
        };
        self.reload(reload, window, cx);
    }

    /// Runs the statement again and shows its rows in place of the current ones.
    pub(super) fn refresh_results(
        &mut self,
        _: &RefreshResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        if !can_rerun(self.connection.kind, self.statement()) {
            self.report(
                "Only a single statement that just reads can be run again",
                cx,
            );
            return;
        }
        let reload = Reload {
            row_limit: self.row_limit,
            filter: self.filter.clone(),
            activity: "Refreshing…",
        };
        self.reload_after_discarding(reload, "Refreshing", "Refresh", window, cx);
    }

    /// Reloads, asking first if that would discard staged changes.
    pub(super) fn reload_after_discarding(
        &mut self,
        reload: Reload,
        action: &'static str,
        button: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.staged.is_empty() {
            self.reload(reload, window, cx);
            return;
        }
        let count = self.staged.change_count();
        let noun = if count == 1 { "change" } else { "changes" };
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{action} discards {count} unsaved {noun}"),
            None,
            &["Cancel", button],
            cx,
        );
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let is_confirmed = answer.await == Ok(1);
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if is_confirmed {
                    this.reload(reload, window, cx);
                }
            })
            .log_err();
        }));
    }

    /// Staged changes are thrown away once the new rows have arrived.
    fn reload(&mut self, reload: Reload, window: &mut Window, cx: &mut Context<Self>) {
        let Reload {
            row_limit,
            filter,
            activity,
        } = reload;
        let session = if self.needs_own_session {
            Arc::new(QuerySession::default())
        } else {
            self.connection.session.session.clone()
        };
        if let Err(error) = self.claim_session(session.clone(), activity, cx) {
            self.report_error(&error, cx);
            return;
        }
        let client = self.connection.client.clone();
        let statement = filter
            .as_ref()
            .map_or(&self.statement, |filter| &filter.statement)
            .clone();
        let history_statement = statement.clone();
        let parameters = self.parameters.clone();
        let started_at = Instant::now();
        let output = Tokio::spawn_result(cx, async move {
            client
                .run_with_parameters(&session, &statement, &parameters, row_limit)
                .await
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let output = output.await;
            this.update(cx, |this, cx| {
                this.task = None;
                this.release_session(cx);
                let elapsed = started_at.elapsed();
                let outcome = match output {
                    Ok(output) => {
                        this.filter = filter;
                        this.show_reloaded(output, row_limit, elapsed, cx);
                        this.summary.to_string()
                    }
                    Err(error) => {
                        this.report_error(&error, cx);
                        failed_outcome(&error, &this.parameters)
                    }
                };
                query_history::record(
                    this.connection.id.clone(),
                    history_statement,
                    elapsed,
                    outcome,
                    cx,
                );
            })
            .log_err();
        }));
    }

    fn show_reloaded(
        &mut self,
        mut output: QueryOutput,
        row_limit: usize,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        // Only a session of its own was lost if that one had to be reset.
        let lost_shared_session = output.session_reset && !self.needs_own_session;
        self.needs_own_session |= output.session_reset;
        output.session_reset = lost_shared_session;
        self.summary = summary(&output, elapsed, row_limit).into();
        self.truncated = output.truncated;
        self.is_size_limited = output.truncated && output.rows.len() < row_limit;
        self.row_limit = row_limit;
        self.discard_staged(cx);
        self.rows = shared_rows(output.rows);
        self.document_ids = output.document_ids;
        self.staged = StagedChanges::new(self.rows.len());
        self.shown_edits.clear();
        // A result without rows may come without column names.
        if output.columns == self.columns || self.rows.is_empty() {
            let rows = table_rows(&self.rows, self.columns.len());
            self.table.update(cx, |table, cx| {
                table.replace_rows(rows, cx);
                table.ensure_selection(cx);
            });
            cx.emit(SearchEvent::MatchesInvalidated);
        } else {
            self.columns = output.columns;
            let contents = table_contents(&self.columns, &self.rows);
            self.table
                .update(cx, |table, cx| table.set_contents(contents, cx));
            self.load_column_details(cx);
        }
        self.status = ResultsStatus::Idle;
        cx.notify();
    }
}
