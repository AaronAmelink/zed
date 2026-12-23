//! Opens the whole value of the focused cell in a window.

use anyhow::Context as _;
use gpui::{Context, SharedString, TaskExt as _, Window};

use super::ResultsView;
use crate::{
    ViewCell,
    value_viewer::{ValueViewer, indented_json},
};

impl ResultsView {
    pub(super) fn view_cell(&mut self, _: &ViewCell, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        let Some((row, column)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let Some(name) = self.columns.get(column) else {
            return;
        };
        let type_name = self
            .column_details
            .get(column)
            .and_then(Option::as_ref)
            .map(|details| details.type_name.as_str())
            .filter(|type_name| !type_name.is_empty());
        let title = SharedString::from(match type_name {
            Some(type_name) => format!("{name} ({type_name})"),
            None => name.clone(),
        });
        let value = match self.current_value(row, column) {
            Some(Some(text)) => text,
            Some(None) => "NULL".to_string(),
            None => "DEFAULT".to_string(),
        };
        let (text, is_json) = match indented_json(&value) {
            Some(indented) => (indented, true),
            None => (value, false),
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let languages = workspace.read(cx).project().read(cx).languages().clone();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let language = if is_json {
                Some(
                    languages
                        .language_for_name("JSON")
                        .await
                        .context("loading JSON highlighting"),
                )
            } else {
                None
            };
            // The value is worth showing even without highlighting.
            let language = language.and_then(util::ResultExt::log_err);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    ValueViewer::new(title, text, language, window, cx)
                });
            })
        })
        .detach_and_log_err(cx);
    }
}
