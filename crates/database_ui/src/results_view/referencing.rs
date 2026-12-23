//! Opens the rows that reference a row, and the structure of the table behind the results.

use database_client::{DatabaseClient, MAX_QUERY_ROWS, Reference, References, source_table};
use futures::{StreamExt as _, channel::mpsc, stream};
use gpui::{Context, Task, Window};
use gpui_tokio::Tokio;
use util::ResultExt as _;

use super::{ResultsStatus, ResultsView};
use crate::{
    ShowReferencingRows, ShowTableStructure,
    choice_picker::{Choice, ChoicePicker},
    commands, error_message,
};

/// Each count takes a connection of its own.
const CONCURRENT_COUNTS: usize = 4;

fn count_label(count: usize) -> String {
    match count {
        1 => "1 row".to_string(),
        count if count > MAX_QUERY_ROWS => format!("{MAX_QUERY_ROWS}+ rows"),
        count => format!("{count} rows"),
    }
}

impl ResultsView {
    pub(super) fn show_table_structure(
        &mut self,
        _: &ShowTableStructure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = match source_table(self.connection.kind, self.statement(), &self.columns) {
            Ok(path) => path,
            Err(error) => {
                self.report_error(&error, cx);
                return;
            }
        };
        let connection = self.connection.id.clone();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    commands::open_structure(connection, path, workspace, window, cx);
                })
                .log_err();
        });
    }

    pub(super) fn show_referencing_rows(
        &mut self,
        _: &ShowReferencingRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_occupied(cx) {
            return;
        }
        let Some((row, _)) = self.table.read(cx).focused_cell() else {
            return;
        };
        if let Err(error) = self.ensure_query_editor_open(cx) {
            self.report_error(&error, cx);
            return;
        }
        if self.staged.is_inserted(row) {
            self.report("This row isn't saved yet, so no rows can reference it", cx);
            return;
        }
        let session = self.connection.session.session.clone();
        if let Err(error) =
            self.claim_session(session.clone(), "Finding the referencing tables…", cx)
        {
            self.report_error(&error, cx);
            return;
        }
        let client = self.connection.client.clone();
        let statement = self.statement().to_string();
        let columns = self.columns.clone();
        let values = self.original_row(row);
        let references = Tokio::spawn_result(cx, async move {
            client
                .referencing_rows(&session, &statement, &columns, &values)
                .await
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let references = references.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                this.release_session(cx);
                this.status = ResultsStatus::Idle;
                match references {
                    Ok(references) => this.open_references(references, window, cx),
                    Err(error) => this.report_error(&error, cx),
                }
            })
            .log_err();
        }));
    }

    fn open_references(
        &mut self,
        References { table, references }: References,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match references.as_slice() {
            [] => self.report(format!("No tables reference {table}"), cx),
            [reference] => {
                let results_id = cx.entity_id();
                let statement = reference.statement.clone();
                self.query_view
                    .update(cx, |view, cx| {
                        view.run_from(results_id, statement, window, cx)
                    })
                    .log_err();
            }
            _ => self.pick_reference(references, window, cx),
        }
    }

    fn pick_reference(
        &mut self,
        references: Vec<Reference>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let results_id = cx.entity_id();
        let choices = references
            .iter()
            .map(|reference| {
                let query_view = self.query_view.clone();
                let statement = reference.statement.clone();
                Choice {
                    label: format!("{} ({})", reference.table, reference.columns.join(", ")).into(),
                    detail: Some("…".into()),
                    open: std::rc::Rc::new(move |window, cx| {
                        query_view
                            .update(cx, |view, cx| {
                                view.run_from(results_id, statement.clone(), window, cx)
                            })
                            .log_err();
                    }),
                }
            })
            .collect();
        let client = self.connection.client.clone();
        let workspace = self.workspace.clone();
        // The workspace may be dispatching the action that led here.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let Some(picker) = commands::show_picker(
                        workspace,
                        "Show referencing rows…",
                        "No tables",
                        window,
                        cx,
                    ) else {
                        return;
                    };
                    picker.update(cx, |picker, cx| {
                        picker.show(Ok(choices), window, cx);
                        let counting = count_references(client, references, cx);
                        picker.load_details(counting);
                    });
                })
                .log_err();
        });
    }
}

/// Shows the number of rows of each reference in the picker as it arrives.
fn count_references(
    client: DatabaseClient,
    references: Vec<Reference>,
    cx: &mut Context<ChoicePicker>,
) -> Task<()> {
    let (sender, mut counts) = mpsc::unbounded();
    let counting = Tokio::spawn(cx, async move {
        stream::iter(references.into_iter().enumerate())
            .map(|(index, reference)| {
                let client = client.clone();
                async move { (index, client.count_references(&reference).await) }
            })
            .buffer_unordered(CONCURRENT_COUNTS)
            .for_each(|count| {
                // Fails only once the picker is closed, which also ends this task.
                sender.unbounded_send(count).log_err();
                futures::future::ready(())
            })
            .await;
    });
    cx.spawn(async move |picker, cx| {
        while let Some((index, count)) = counts.next().await {
            let detail = match count {
                Ok(count) => count_label(count),
                Err(error) => format!("count failed: {}", error_message(&error)),
            };
            if picker
                .update(cx, |picker, cx| picker.set_detail(index, detail.into(), cx))
                .is_err()
            {
                return;
            }
        }
        counting.await.log_err();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_count_label() {
        assert_eq!(count_label(0), "0 rows");
        assert_eq!(count_label(1), "1 row");
        assert_eq!(count_label(1000), "1000 rows");
        assert_eq!(count_label(1001), "1000+ rows");
    }
}
