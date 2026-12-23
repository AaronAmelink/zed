//! Lets the server filter the rows, by adding a condition to the statement of the results.

use std::{cell::RefCell, rc::Rc};

use database_client::{
    DatabaseKind, MAX_QUERY_ROWS, SqlDialect, TableSchema, ensure_filterable, filtered_statement,
};
use editor::{Editor, actions::SelectAll};
use gpui::{AppContext as _, Context, Entity, Focusable as _, Window};
use ui::{IconButton, Tooltip, prelude::*};

use super::{ResultsView, load_more::Reload};
use crate::{FilterRows, completions::SchemaCompletionProvider};

/// A condition that the rows meet besides those of the original statement.
#[derive(Clone)]
pub(super) struct RowFilter {
    pub(super) condition: String,
    pub(super) statement: String,
}

impl ResultsView {
    pub(super) fn filter_rows(
        &mut self,
        _: &FilterRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        if self.is_occupied(cx) {
            return;
        }
        if let Err(error) = ensure_filterable(self.connection.kind, &self.statement) {
            self.report(error.to_string(), cx);
            return;
        }
        let editor = self.new_filter_editor(window, cx);
        window.focus(&editor.focus_handle(cx), cx);
        self.filter_input = Some(editor);
        cx.notify();
    }

    fn new_filter_editor(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Editor> {
        let kind = self.connection.kind;
        let columns = TableSchema {
            columns: self.columns.clone(),
            ..TableSchema::default()
        };
        let condition = self
            .filter
            .as_ref()
            .map(|filter| filter.condition.clone())
            .unwrap_or_default();
        cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_use_modal_editing(false);
            editor.set_completion_provider(Some(Rc::new(SchemaCompletionProvider {
                tables: Rc::new(RefCell::new(vec![columns])),
                dialect: SqlDialect::for_kind(kind),
            })));
            let placeholder = if kind == DatabaseKind::Mongo {
                "{ \"field\": \"value\" }"
            } else {
                "column = 'value'"
            };
            editor.set_placeholder_text(placeholder, window, cx);
            editor.set_text(condition, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor
        })
    }

    fn apply_filter_input(
        &mut self,
        _: &menu::Confirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.filter_input else {
            return;
        };
        let condition = editor.read(cx).text(cx).trim().to_string();
        self.apply_filter(condition, window, cx);
    }

    /// Runs the statement again with `condition` added, or without one if it's empty.
    fn apply_filter(&mut self, condition: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_occupied(cx) {
            return;
        }
        let filter = if condition.is_empty() {
            None
        } else {
            match filtered_statement(self.connection.kind, &self.statement, &condition) {
                Ok(statement) => Some(RowFilter {
                    condition,
                    statement,
                }),
                Err(error) => {
                    self.report_error(&error, cx);
                    return;
                }
            }
        };
        self.close_filter_input(window, cx);
        if filter.is_none() && self.filter.is_none() {
            return;
        }
        let reload = Reload {
            row_limit: MAX_QUERY_ROWS,
            filter,
            activity: "Filtering…",
        };
        self.reload_after_discarding(reload, "Filtering", "Filter", window, cx);
    }

    fn dismiss_filter_input(
        &mut self,
        _: &menu::Cancel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_filter_input(window, cx);
    }

    fn close_filter_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_input.take().is_some() {
            window.focus(&self.table.focus_handle(cx), cx);
            cx.notify();
        }
    }

    /// The input while a condition is typed, and otherwise the condition that is in effect.
    pub(super) fn render_filter_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let bar = h_flex()
            .flex_none()
            .w_full()
            .gap_2()
            .px_2()
            .py_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant);
        let label = Label::new("WHERE")
            .size(LabelSize::Small)
            .color(Color::Muted);
        if let Some(editor) = &self.filter_input {
            return Some(
                bar.key_context("DatabaseFilterInput")
                    .on_action(cx.listener(Self::apply_filter_input))
                    .on_action(cx.listener(Self::dismiss_filter_input))
                    .child(label)
                    .child(div().flex_1().font_buffer(cx).child(editor.clone())),
            );
        }
        let filter = self.filter.as_ref()?;
        Some(
            bar.child(label).child(
                h_flex()
                    .debug_selector(|| "results-filter-chip".into())
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .bg(cx.theme().colors().element_background)
                    .child(
                        Label::new(filter.condition.clone())
                            .size(LabelSize::Small)
                            .single_line(),
                    )
                    .child(
                        div()
                            .debug_selector(|| "results-filter-remove".into())
                            .child(
                                IconButton::new("remove-filter", IconName::Close)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip(Tooltip::text("Remove Filter"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.apply_filter(String::new(), window, cx);
                                    })),
                            ),
                    ),
            ),
        )
    }
}
