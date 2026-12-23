//! A read-only tab with the differences between pinned results and others.

use std::{collections::HashMap, sync::Arc};

use database_client::ConnectionColor;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString, Task, Window,
};
use tabular_data_preview::{
    Highlight, Highlights, TableView,
    types::{LineNumber, TableCell, TableLikeContent},
};
use ui::{prelude::*, table_row::TableRow};
use util::ResultExt as _;
use workspace::item::{Item, ItemEvent};

use crate::{
    ToggleUnchangedRows,
    comparison::{Comparison, RowState, Snapshot, compare},
    connection_store::ConnectionId,
    safeguards::tab_icon,
};

pub struct ComparisonView {
    connection: ConnectionId,
    color: Option<ConnectionColor>,
    pub(crate) table: Entity<TableView>,
    /// `None` while the results are being compared.
    pub(crate) comparison: Option<Comparison>,
    shows_unchanged: bool,
    focus_handle: FocusHandle,
    _comparison_task: Task<()>,
}

impl ComparisonView {
    pub(crate) fn new(
        connection: ConnectionId,
        color: Option<ConnectionColor>,
        pinned: Arc<Snapshot>,
        active: Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let table = cx.new(|cx| {
            let mut table = TableView::new(window, cx);
            table.enable_selection();
            table.fit_initial_column_widths();
            table
        });
        let comparison = cx.background_spawn(async move { compare(&pinned, &active) });
        let comparison_task = cx.spawn(async move |this, cx| {
            let comparison = comparison.await;
            this.update(cx, |this, cx| {
                this.comparison = Some(comparison);
                this.show_rows(cx);
            })
            .log_err();
        });
        let focus_handle = cx.focus_handle();
        cx.on_focus(&focus_handle, window, |this, window, cx| {
            this.table.focus_handle(cx).focus(window, cx);
        })
        .detach();
        Self {
            connection,
            color,
            table,
            comparison: None,
            shows_unchanged: false,
            focus_handle,
            _comparison_task: comparison_task,
        }
    }

    pub(crate) fn connection_id(&self) -> &ConnectionId {
        &self.connection
    }

    fn show_rows(&mut self, cx: &mut Context<Self>) {
        let Some(comparison) = &self.comparison else {
            return;
        };
        let column_count = comparison.columns.len();
        let shown = comparison
            .rows
            .iter()
            .filter(|row| self.shows_unchanged || row.state != RowState::Unchanged)
            .collect::<Vec<_>>();
        let mut row_highlights = HashMap::new();
        let mut cell_highlights = HashMap::new();
        for (index, row) in shown.iter().enumerate() {
            match row.state {
                RowState::Added => {
                    row_highlights.insert(index, Highlight::Created);
                }
                RowState::Removed => {
                    row_highlights.insert(index, Highlight::Deleted);
                }
                RowState::Changed | RowState::Unchanged => {}
            }
            for &column in &row.changed {
                cell_highlights.insert((index, column), Highlight::Modified);
            }
        }
        let text_row = |texts: &mut dyn Iterator<Item = SharedString>| {
            TableRow::from_vec(texts.map(TableCell::Generated).collect(), column_count)
        };
        let contents = TableLikeContent {
            number_of_cols: column_count,
            headers: text_row(&mut comparison.columns.iter().map(|name| name.clone().into())),
            rows: shown
                .iter()
                .map(|row| text_row(&mut row.cells.iter().cloned()))
                .collect(),
            line_numbers: (1..=shown.len()).map(LineNumber::Line).collect(),
        };
        self.table.update(cx, |table, cx| {
            table.set_contents(contents, cx);
            table.set_highlights(
                Highlights {
                    rows: row_highlights,
                    cells: cell_highlights,
                },
                cx,
            );
            table.ensure_selection(cx);
        });
        cx.notify();
    }

    fn toggle_unchanged(
        &mut self,
        _: &ToggleUnchangedRows,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shows_unchanged = !self.shows_unchanged;
        self.show_rows(cx);
    }

    pub(crate) fn register_actions(element: Div, view: &Entity<Self>, window: &mut Window) -> Div {
        element.on_action(window.listener_for(view, Self::toggle_unchanged))
    }
}

impl Render for ComparisonView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let summary: SharedString = self.comparison.as_ref().map_or_else(
            || "Comparing…".into(),
            |comparison| comparison.summary().into(),
        );
        Self::register_actions(v_flex(), &cx.entity(), window)
            .key_context("DatabaseComparison")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(div().flex_1().min_h_0().child(self.table.clone()))
            .child(
                h_flex()
                    .flex_none()
                    .w_full()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().toolbar_background)
                    .child(Label::new(summary).size(LabelSize::Small)),
            )
    }
}

impl Focusable for ComparisonView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for ComparisonView {}

impl Item for ComparisonView {
    type Event = ItemEvent;

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("{} comparison", self.connection.name).into()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        Some(tab_icon(IconName::Table, self.color, cx))
    }
}
