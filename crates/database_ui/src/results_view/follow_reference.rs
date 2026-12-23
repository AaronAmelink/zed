//! Opens the row that a foreign key points to.

use anyhow::Context as _;
use gpui::{Context, Window};
use gpui_tokio::Tokio;
use util::ResultExt as _;

use super::{ResultsStatus, ResultsView};
use crate::FollowForeignKey;

impl ResultsView {
    pub(super) fn follow_foreign_key(
        &mut self,
        _: &FollowForeignKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_occupied(cx) {
            return;
        }
        let Some((row, column)) = self.table.read(cx).focused_cell() else {
            return;
        };
        if let Err(error) = self.ensure_query_editor_open(cx) {
            self.report_error(&error, cx);
            return;
        }
        if self.current_value(row, column).flatten().is_none() {
            self.report("This cell has no value, so it references no row", cx);
            return;
        }
        let session = self.connection.session.session.clone();
        if let Err(error) = self.claim_session(session.clone(), "Finding the referenced row…", cx)
        {
            self.report_error(&error, cx);
            return;
        }
        let client = self.connection.client.clone();
        let statement = self.statement().to_string();
        let columns = self.columns.clone();
        let values = self.current_row(row);
        let query = Tokio::spawn_result(cx, async move {
            client
                .referenced_row(&session, &statement, &columns, &values, column)
                .await
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let query = query.await.context("can't follow this cell");
            let query_view = this.update(cx, |this, cx| {
                this.task = None;
                this.release_session(cx);
                this.status = ResultsStatus::Idle;
                this.query_view.clone()
            });
            let Some(query_view) = query_view.log_err() else {
                return;
            };
            match query {
                Ok(Some(query)) => {
                    let results_id = this.entity_id();
                    query_view
                        .update_in(cx, |view, window, cx| {
                            view.run_from(results_id, query, window, cx)
                        })
                        .log_err();
                }
                Ok(None) => {
                    this.update(cx, |this, cx| {
                        this.report("This cell has no foreign key", cx);
                    })
                    .log_err();
                }
                Err(error) => {
                    this.update(cx, |this, cx| this.report_error(&error, cx))
                        .log_err();
                }
            }
        }));
    }
}
