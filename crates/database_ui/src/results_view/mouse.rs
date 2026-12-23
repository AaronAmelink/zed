//! The toolbar, the context menus and what clicking in the grid does.

use gpui::{
    Action, App, Context, DismissEvent, Entity, Focusable as _, MouseButton, Pixels, Point,
    SharedString, Window, anchored, deferred,
};
use tabular_data_preview::{FitAllColumns, TableView, TableViewEvent};
use ui::{ContextMenu, IconButton, TintColor, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::searchable::SearchEvent;

use super::{ResultsView, editing::EditStart, vim::Mode};
use crate::{
    CopyCells, CopyResultsAs, CopyRows, DeleteRows, DiscardChanges, DuplicateRow, EditCell,
    EditCellInWindow, ExportResults, FilterRows, FollowForeignKey, NewQuery, NewRow, RedoChange,
    RefreshResults, SaveNull, ShowQuery, ShowReferencingRows, UndoChange, ViewCell,
    results_view::cell_input::Caret,
};

const READ_ONLY_REASON: &str = "This connection is read-only";

pub(super) struct OpenContextMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    _subscription: gpui::Subscription,
}

impl ResultsView {
    pub(super) fn handle_table_event(
        &mut self,
        _: &Entity<TableView>,
        event: &TableViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match *event {
            TableViewEvent::CellDoubleClicked { row, column } => {
                let start = EditStart::Value(Caret::SelectAll);
                self.start_editing(row, column, start, window, cx);
            }
            TableViewEvent::CellRightClicked {
                row,
                column,
                position,
            } => {
                self.finish_cell_input(window, cx);
                if !self
                    .table
                    .read(cx)
                    .selected_cells()
                    .contains(&(row, column))
                {
                    if self.mode != Mode::Normal {
                        self.leave_visual_mode(cx);
                    }
                    self.table
                        .update(cx, |table, cx| table.select_cell(row, column, window, cx));
                }
                let menu = self.cell_menu(row, column, window, cx);
                self.open_context_menu(menu, position, window, cx);
            }
            TableViewEvent::HeaderRightClicked { column, position } => {
                self.finish_cell_input(window, cx);
                let menu = self.header_menu(column, window, cx);
                self.open_context_menu(menu, position, window, cx);
            }
            TableViewEvent::RowNumberClicked { row, shift } => {
                self.finish_cell_input(window, cx);
                if self.mode != Mode::Normal {
                    self.leave_visual_mode(cx);
                }
                self.table
                    .update(cx, |table, cx| table.select_rows(row, shift, cx));
                cx.notify();
            }
            TableViewEvent::RowsReordered => cx.emit(SearchEvent::MatchesInvalidated),
        }
    }

    fn open_context_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    window.focus(&this.table.focus_handle(cx), cx);
                }
                this.context_menu = None;
                cx.notify();
            });
        self.context_menu = Some(OpenContextMenu {
            menu,
            position,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn cell_menu(
        &self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let table = self.table.clone();
        let focus_handle = table.focus_handle(cx);
        let is_filtered = table.read(cx).has_column_filter(column);
        let selected_rows = table.read(cx).selected_rows();
        let is_restore = selected_rows.iter().all(|row| self.staged.is_deleted(*row));
        let delete_label = match (is_restore, selected_rows.len()) {
            (false, 1) => "Delete Row",
            (false, _) => "Delete Rows",
            (true, 1) => "Restore Row",
            (true, _) => "Restore Rows",
        };
        ContextMenu::build(window, cx, move |menu, _, _| {
            let menu = menu
                .context(focus_handle)
                .action("Edit", Box::new(EditCell))
                .action("Edit in Window", Box::new(EditCellInWindow))
                .action("View Value", Box::new(ViewCell))
                .action("Set to NULL", Box::new(SaveNull))
                .separator()
                .action("Copy", Box::new(CopyCells))
                .action("Copy Row", Box::new(CopyRows))
                .action("Copy As…", Box::new(CopyResultsAs))
                .separator();
            let menu = if is_filtered {
                menu.entry("Clear Column Filter", None, move |_, cx| {
                    table.update(cx, |table, cx| table.clear_column_filter(column, cx));
                })
            } else {
                menu.entry("Filter by This Value", None, move |_, cx| {
                    table.update(cx, |table, cx| table.filter_by_value(row, column, cx));
                })
            };
            menu.action("Follow Reference", Box::new(FollowForeignKey))
                .action("Show Referencing Rows", Box::new(ShowReferencingRows))
                .separator()
                .action("New Row", Box::new(NewRow))
                .action("Duplicate Row", Box::new(DuplicateRow))
                .action(delete_label, Box::new(DeleteRows))
        })
    }

    fn header_menu(
        &self,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let table = self.table.clone();
        let name = self.columns.get(column).cloned().unwrap_or_default();
        ContextMenu::build(window, cx, move |menu, _, _| {
            let sort = |sorting: Option<(usize, bool)>| {
                let table = table.clone();
                move |_: &mut Window, cx: &mut App| {
                    table.update(cx, |table, cx| table.set_sorting(sorting, cx));
                }
            };
            menu.entry("Sort Ascending", None, sort(Some((column, false))))
                .entry("Sort Descending", None, sort(Some((column, true))))
                .entry("Clear Sort", None, sort(None))
                .separator()
                .entry("Fit Column", None, {
                    let table = table.clone();
                    move |window, cx| {
                        table.update(cx, |table, cx| table.fit_column(column, window, cx));
                    }
                })
                .entry("Fit All Columns", None, {
                    let table = table.clone();
                    move |window, cx| {
                        table.update(cx, |table, cx| table.fit_all_columns(window, cx));
                    }
                })
                .separator()
                .entry("Copy Column Name", None, move |_, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone()));
                })
        })
    }

    pub(super) fn render_context_menu(&self) -> Option<impl IntoElement> {
        self.context_menu.as_ref().map(|open| {
            deferred(
                anchored()
                    .position(open.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(open.menu.clone()),
            )
            .with_priority(1)
        })
    }

    /// Whether the connection and the statement allow new rows.
    pub(super) fn can_add_rows(&self, cx: &App) -> bool {
        self.has_editable_rows && self.ensure_writable(cx).is_ok()
    }

    pub(super) fn show_query(
        &mut self,
        _: &ShowQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.ensure_query_editor_open(cx) {
            self.report_error(&error, cx);
            return;
        }
        let Some(query_view) = self.query_view.upgrade() else {
            return;
        };
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.activate_item(&query_view, true, true, window, cx);
                })
                .log_err();
        });
    }

    fn toolbar_button(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        action: Box<dyn Action>,
        disabled_reason: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.table.focus_handle(cx);
        let tooltip_action = action.boxed_clone();
        div()
            .debug_selector(move || format!("results-toolbar-{id}"))
            .child(
                IconButton::new(id, icon)
                    .icon_size(IconSize::Small)
                    .disabled(disabled_reason.is_some())
                    .tooltip(move |window, cx| match disabled_reason {
                        Some(reason) => Tooltip::text(reason)(window, cx),
                        None => Tooltip::for_action_in(
                            label,
                            tooltip_action.as_ref(),
                            &focus_handle,
                            cx,
                        ),
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_from_toolbar(action.boxed_clone(), window, cx);
                    })),
            )
    }

    /// Gives the table the focus, so that the action applies to it and keys keep working.
    fn run_from_toolbar(
        &mut self,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_cell_input(window, cx);
        window.focus(&self.table.focus_handle(cx), cx);
        window.dispatch_action(action, cx);
    }

    pub(super) fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let read_only = self.connection.read_only.then_some(READ_ONLY_REASON);
        let change_count = self.staged.change_count();
        let separator = || div().w_px().h_4().mx_1().bg(cx.theme().colors().border);
        let separators = [separator(), separator()];
        let [rows_separator, history_separator] = separators;
        h_flex()
            .flex_none()
            .w_full()
            .gap_0p5()
            .px_1()
            .py_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().toolbar_background)
            // The buttons must not take the focus from the grid.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .child(self.toolbar_button(
                "refresh",
                IconName::ArrowCircle,
                "Refresh",
                Box::new(RefreshResults),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "filter",
                IconName::Filter,
                "Filter",
                Box::new(FilterRows),
                None,
                cx,
            ))
            .child(rows_separator)
            .child(self.toolbar_button(
                "new-row",
                IconName::Plus,
                "New Row",
                Box::new(NewRow),
                read_only,
                cx,
            ))
            .child(self.toolbar_button(
                "duplicate-row",
                IconName::Copy,
                "Duplicate Row",
                Box::new(DuplicateRow),
                read_only,
                cx,
            ))
            .child(self.toolbar_button(
                "delete-rows",
                IconName::Trash,
                "Delete Rows",
                Box::new(DeleteRows),
                read_only,
                cx,
            ))
            .child(history_separator)
            .child(self.toolbar_button(
                "undo",
                IconName::Undo,
                "Undo",
                Box::new(UndoChange),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "redo",
                IconName::RotateCw,
                "Redo",
                Box::new(RedoChange),
                None,
                cx,
            ))
            .when(change_count > 0, |toolbar| {
                let focus_handle = self.table.focus_handle(cx);
                toolbar
                    .child(
                        div()
                            .debug_selector(|| "results-toolbar-save".into())
                            .ml_1()
                            .child(
                                Button::new("save", format!("Save {change_count}"))
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .label_size(LabelSize::Small)
                                    .tooltip(move |_, cx| {
                                        Tooltip::for_action_in(
                                            "Review and Save",
                                            &workspace::Save { save_intent: None },
                                            &focus_handle,
                                            cx,
                                        )
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let save = Box::new(workspace::Save { save_intent: None });
                                        this.run_from_toolbar(save, window, cx);
                                    })),
                            ),
                    )
                    .child(self.toolbar_button(
                        "discard",
                        IconName::Close,
                        "Discard Changes",
                        Box::new(DiscardChanges),
                        None,
                        cx,
                    ))
            })
            .child(div().flex_1())
            .child(self.toolbar_button(
                "new-query",
                IconName::SquarePlus,
                "New Query",
                Box::new(NewQuery),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "show-query",
                IconName::Code,
                "Show Query",
                Box::new(ShowQuery),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "fit-columns",
                IconName::ArrowRightLeft,
                "Fit Columns",
                Box::new(FitAllColumns),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "copy-as",
                IconName::FileMultiple,
                "Copy As…",
                Box::new(CopyResultsAs),
                None,
                cx,
            ))
            .child(self.toolbar_button(
                "export",
                IconName::Download,
                "Export…",
                Box::new(ExportResults),
                None,
                cx,
            ))
    }

    pub(super) fn render_new_row_line(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label: SharedString = "+ New row".into();
        div()
            .id("new-row-line")
            .debug_selector(|| "results-new-row-line".into())
            .flex_none()
            .w_full()
            .px_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .cursor_pointer()
            .hover(|line| line.bg(cx.theme().colors().element_hover))
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(|this, _, window, cx| {
                this.run_from_toolbar(Box::new(NewRow), window, cx);
            }))
            .child(
                Label::new(label)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }
}
