//! Writes the rows as they are shown to a file or the clipboard.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use database_client::ExportFormat;
use gpui::{AppContext as _, AsyncWindowContext, ClipboardItem, Context, Task, WeakEntity, Window};
use gpui_tokio::Tokio;
use util::ResultExt as _;

use super::{ResultsStatus, ResultsView};
use crate::{
    CopyResultsAs, ExportResults,
    export_format_picker::{ExportFormatPicker, file_extension, label},
};

#[derive(Clone, Copy)]
enum Destination {
    File,
    Clipboard,
}

struct Export {
    text: Task<Result<String>>,
    row_count: usize,
}

impl ResultsView {
    pub(super) fn export_results(
        &mut self,
        _: &ExportResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.export(Destination::File, window, cx);
    }

    pub(super) fn copy_results_as(
        &mut self,
        _: &CopyResultsAs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.export(Destination::Clipboard, window, cx);
    }

    fn export(&mut self, destination: Destination, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let exported = Self::choose_and_export(&this, destination, cx).await;
            this.update(cx, |this, cx| {
                this.task = None;
                this.release_session(cx);
                match exported {
                    Ok(Some(message)) => this.report(message, cx),
                    Ok(None) => {
                        this.status = ResultsStatus::Idle;
                        cx.notify();
                    }
                    Err(error) => this.report_error(&error.context("exporting failed"), cx),
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    /// Returns what to report, or `None` if the user chose not to export after all.
    async fn choose_and_export(
        this: &WeakEntity<Self>,
        destination: Destination,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<String>> {
        let (workspace, kind, name) = this.read_with(cx, |this, _| {
            (
                this.workspace.clone(),
                this.connection.kind,
                this.connection.id.name.clone(),
            )
        })?;
        let title = match destination {
            Destination::File => "Export as",
            Destination::Clipboard => "Copy as",
        };
        let Some(format) = ExportFormatPicker::ask(&workspace, title.into(), kind, cx).await else {
            return Ok(None);
        };
        let path = match destination {
            Destination::Clipboard => None,
            Destination::File => {
                let suggested_name = format!("{name}.{}", file_extension(format));
                let chosen = cx.update(|_, cx| {
                    cx.prompt_for_new_path(paths::home_dir(), Some(&suggested_name))
                })?;
                let Some(path) = chosen.await.context("the save dialog closed")?? else {
                    return Ok(None);
                };
                Some(path)
            }
        };

        let export = this.update(cx, |this, cx| this.start_export(format, cx))??;
        let text = export.text.await?;
        let row_count = export.row_count;
        let noun = if row_count == 1 { "row" } else { "rows" };
        let format = label(format);
        let mut message = match path {
            Some(path) => {
                let target = Self::write_export(this, path, text, cx).await?;
                format!("Exported {row_count} {noun} to {}", target.display())
            }
            None => {
                cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(text)))?;
                format!("Copied {row_count} {noun} as {format}")
            }
        };
        if this.read_with(cx, |this, _| !this.staged.is_empty())? {
            message.push_str("; unsaved changes were left out");
        }
        Ok(Some(message))
    }

    fn start_export(&mut self, format: ExportFormat, cx: &mut Context<Self>) -> Result<Export> {
        let rows = self
            .table
            .read(cx)
            .visible_rows()
            .into_iter()
            .filter(|&row| !self.staged.is_inserted(row))
            .map(|row| self.original_row(row))
            .collect::<Vec<_>>();
        let row_count = rows.len();
        let session = self.connection.session.session.clone();
        self.claim_session(session.clone(), "Exporting…", cx)?;
        let client = self.connection.client.clone();
        let statement = self.statement().to_string();
        let columns = self.columns.clone();
        let text = Tokio::spawn_result(cx, async move {
            client
                .export(&session, format, &statement, &columns, &rows)
                .await
        });
        Ok(Export { text, row_count })
    }

    async fn write_export(
        this: &WeakEntity<Self>,
        path: PathBuf,
        text: String,
        cx: &mut AsyncWindowContext,
    ) -> Result<PathBuf> {
        let fs = this.read_with(cx, |this, _| this.connection.fs.clone())?;
        let target = path.clone();
        cx.background_spawn(async move { fs.atomic_write(target, text).await })
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }
}
