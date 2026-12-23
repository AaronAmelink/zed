//! Asks the catalog about the columns of a result, for header tooltips and dropdowns.

use anyhow::Context as _;
use database_client::{ColumnDetails, QuerySession, ensure_rows_editable};
use gpui::{Context, SharedString};
use gpui_tokio::Tokio;
use util::ResultExt as _;

use super::ResultsView;

impl ResultsView {
    pub(super) fn load_column_details(&mut self, cx: &mut Context<Self>) {
        self.column_details.clear();
        self.primary_key.clear();
        self.duplicable = None;
        self.column_details_task = None;
        self.table
            .update(cx, |table, cx| table.set_header_tooltips(Vec::new(), cx));
        self.has_editable_rows =
            ensure_rows_editable(self.connection.kind, self.statement(), &self.columns).is_ok();
        if !self.has_editable_rows {
            return;
        }
        let client = self.connection.client.clone();
        let statement = self.statement().to_string();
        let columns = self.columns.clone();
        // Sessions of their own can't disturb a transaction that is open in the shared one.
        let catalog = Tokio::spawn(cx, async move {
            let details = client
                .column_details(&QuerySession::default(), &statement, &columns)
                .await
                .context("loading column details")
                .log_err();
            let duplicable = client
                .duplicable_columns(&QuerySession::default(), &statement, &columns)
                .await
                .context("finding the columns of the table")
                .log_err();
            let primary_key = client
                .primary_key_columns(&QuerySession::default(), &statement, &columns)
                .await
                .context("finding the primary key")
                .log_err();
            (details, duplicable, primary_key)
        });
        self.column_details_task = Some(cx.spawn(async move |this, cx| {
            let Some((details, duplicable, primary_key)) =
                catalog.await.context("loading column details").log_err()
            else {
                return;
            };
            this.update(cx, |this, cx| {
                this.duplicable = duplicable;
                this.primary_key = primary_key.unwrap_or_default();
                if let Some(details) = details {
                    this.show_column_details(details, cx);
                }
            })
            .log_err();
        }));
    }

    fn show_column_details(&mut self, details: Vec<Option<ColumnDetails>>, cx: &mut Context<Self>) {
        let tooltips = self
            .columns
            .iter()
            .zip(&details)
            .map(|(name, details)| header_tooltip(name, details.as_ref()))
            .collect();
        self.column_details = details;
        self.table
            .update(cx, |table, cx| table.set_header_tooltips(tooltips, cx));
    }
}

fn header_tooltip(name: &str, details: Option<&ColumnDetails>) -> Vec<SharedString> {
    let mut lines = vec![SharedString::from(name.to_string())];
    if let Some(details) = details {
        if !details.type_name.is_empty() {
            lines.push(details.type_name.clone().into());
        }
        if details.is_primary_key {
            lines.push("primary key".into());
        }
        if details.is_nullable {
            lines.push("nullable".into());
        }
    }
    lines
}
