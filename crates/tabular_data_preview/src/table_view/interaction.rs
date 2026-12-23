//! What a producer of editable content needs: mouse events, an input inside a cell, and control
//! over selection, sorting and filtering.

use gpui::{AnyView, Context, EventEmitter, Pixels, Point, Window};
use ui::SharedString;

use super::{CellSelection, TableView};
use crate::{
    MoveUnit, NavigationDirection,
    table_data_engine::sorting_by_column::{AppliedSorting, SortDirection},
    types::{AnyColumn, DataCellId, DataRow, DisplayRow},
};

/// Rows are data indices into the contents. Only emitted after
/// [`TableView::set_custom_mouse_actions`].
#[derive(Clone, Debug, PartialEq)]
pub enum TableViewEvent {
    CellDoubleClicked {
        row: usize,
        column: usize,
    },
    CellRightClicked {
        row: usize,
        column: usize,
        position: Point<Pixels>,
    },
    HeaderRightClicked {
        column: usize,
        position: Point<Pixels>,
    },
    RowNumberClicked {
        row: usize,
        shift: bool,
    },
    /// Sorting or filtering changed which rows are shown, or their order.
    RowsReordered,
}

pub(crate) struct EmbeddedCell {
    pub row: usize,
    pub column: usize,
    pub view: AnyView,
}

impl EventEmitter<TableViewEvent> for TableView {}

impl TableView {
    /// Replaces copying on right-click with [`TableViewEvent`]s.
    pub fn set_custom_mouse_actions(&mut self, has_custom_mouse_actions: bool) {
        self.has_custom_mouse_actions = has_custom_mouse_actions;
    }

    /// The lines to show when hovering each column's name.
    pub fn set_header_tooltips(
        &mut self,
        tooltips: Vec<Vec<SharedString>>,
        cx: &mut Context<Self>,
    ) {
        self.header_tooltips = tooltips;
        cx.notify();
    }

    /// Shows `view` in a cell in place of its text.
    pub fn set_embedded_cell(
        &mut self,
        cell: Option<(usize, usize, AnyView)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_widened_column(cx);
        self.embedded_cell = cell.map(|(row, column, view)| EmbeddedCell { row, column, view });
        if let Some(column) = self.embedded_cell.as_ref().map(|cell| cell.column) {
            self.widen_for_embedded_cell(column, window, cx);
            self.scroll_to_reveal_column(column, window, cx);
        }
        cx.notify();
    }

    /// Selects whole rows, from the one already selected if `extend` is set.
    pub fn select_rows(&mut self, row: usize, extend: bool, cx: &mut Context<Self>) {
        let Some(last_column) = self.engine.contents.number_of_cols.checked_sub(1) else {
            return;
        };
        let anchor_row = self
            .selection
            .filter(|_| extend)
            .map_or(DataRow(row), |selection| selection.anchor.row);
        self.selection = Some(CellSelection::new(
            DataCellId::new(anchor_row, AnyColumn(last_column)),
            DataCellId::new(DataRow(row), AnyColumn(0)),
        ));
        cx.notify();
    }

    /// The selected cells by data row and column, in the order shown.
    pub fn selected_cells(&self) -> Vec<(usize, usize)> {
        let mapping = self.engine.d2d_mapping();
        let Some((rows, columns)) = self.selection_bounds() else {
            return Vec::new();
        };
        rows.filter_map(|row| mapping.get_data_row(DisplayRow(row)))
            .flat_map(|row| columns.clone().map(move |column| (row.0, column)))
            .collect()
    }

    /// How many rows and columns are selected.
    pub fn selection_size(&self) -> Option<(usize, usize)> {
        let (rows, columns) = self.selection_bounds()?;
        Some((rows.count(), columns.count()))
    }

    pub fn set_whole_row_selection(&mut self, selects_whole_rows: bool, cx: &mut Context<Self>) {
        self.selects_whole_rows = selects_whole_rows;
        cx.notify();
    }

    /// Puts the cursor on the other end of the selection.
    pub fn swap_selection_ends(&mut self, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            std::mem::swap(&mut selection.anchor, &mut selection.focus);
            cx.notify();
        }
    }

    /// Moves the cursor `count` times. With a count, moving to the first or last row goes to the
    /// row of that number instead.
    pub fn move_cursor(
        &mut self,
        direction: NavigationDirection,
        unit: MoveUnit,
        count: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_vertical = matches!(
            direction,
            NavigationDirection::Up | NavigationDirection::Down
        );
        if unit == MoveUnit::Edge && is_vertical {
            let column = self.selection.map_or(0, |selection| selection.focus.col.0);
            self.move_to_position(count.saturating_sub(1), column, extend, window, cx);
            return;
        }
        let reachable =
            self.engine.d2d_mapping().visible_row_count() + self.engine.contents.number_of_cols;
        for _ in 0..count.min(reachable) {
            self.navigate(direction, unit, extend, window, cx);
        }
    }

    /// Moves the cursor by cells, continuing on the neighboring row at the end of one.
    pub fn move_across_cells(
        &mut self,
        is_forward: bool,
        count: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let column_count = self.engine.contents.number_of_cols;
        let cell_count = self.engine.d2d_mapping().visible_row_count() * column_count;
        let Some(focus) = self.selection.map(|selection| selection.focus) else {
            return;
        };
        let Some(DisplayRow(row)) = self.engine.d2d_mapping().get_display_row(focus.row) else {
            return;
        };
        let position = row * column_count + focus.col.0;
        let position = if is_forward {
            position
                .saturating_add(count)
                .min(cell_count.saturating_sub(1))
        } else {
            position.saturating_sub(count)
        };
        self.move_to_position(
            position / column_count,
            position % column_count,
            extend,
            window,
            cx,
        );
    }

    fn move_to_position(
        &mut self,
        display_row: usize,
        column: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mapping = self.engine.d2d_mapping();
        let Some(last_row) = mapping.visible_row_count().checked_sub(1) else {
            return;
        };
        let display_row = display_row.min(last_row);
        let Some(row) = mapping.get_data_row(DisplayRow(display_row)) else {
            return;
        };
        let cell = DataCellId::new(row, AnyColumn(column));
        let anchor = self
            .selection
            .filter(|_| extend)
            .map_or(cell, |selection| selection.anchor);
        self.selection = Some(CellSelection::new(anchor, cell));
        self.scroll_to_reveal_row(display_row, NavigationDirection::Down);
        self.scroll_to_reveal_column(column, window, cx);
        cx.notify();
    }

    /// Marks the cells that a search found, by data row and column.
    pub fn set_search_matches(
        &mut self,
        matches: impl IntoIterator<Item = (usize, usize)>,
        active: Option<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        self.search_matches = matches.into_iter().collect();
        self.active_search_match = active;
        cx.notify();
    }

    pub fn has_column_filter(&self, column: usize) -> bool {
        self.engine.has_active_filters(AnyColumn(column))
    }

    /// Shows only the rows that have the same value as this cell in its column.
    pub fn filter_by_value(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        let value = self
            .engine
            .contents
            .rows
            .get(row)
            .and_then(|cells| cells.get(AnyColumn(column)))
            .and_then(|cell| cell.display_value())
            .cloned();
        self.engine.clear_filters_for_col(AnyColumn(column));
        self.toggle_filter(AnyColumn(column), value, cx);
    }

    pub fn clear_column_filter(&mut self, column: usize, cx: &mut Context<Self>) {
        self.clear_filters(AnyColumn(column), cx);
    }

    /// Sorts by a column, descending if the flag is set, or not at all.
    pub fn set_sorting(&mut self, sorting: Option<(usize, bool)>, cx: &mut Context<Self>) {
        self.engine.applied_sorting = sorting.map(|(column, is_descending)| AppliedSorting {
            col_idx: AnyColumn(column),
            direction: if is_descending {
                SortDirection::Desc
            } else {
                SortDirection::Asc
            },
        });
        self.apply_filter_sort(cx);
    }

    pub(crate) fn handle_row_number_mouse_down(
        &mut self,
        row: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        window.prevent_default();
        self.is_selecting_rows = true;
        cx.emit(TableViewEvent::RowNumberClicked { row, shift });
    }

    pub(crate) fn handle_row_number_drag(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.is_selecting_rows && !cx.has_active_drag() {
            cx.emit(TableViewEvent::RowNumberClicked { row, shift: true });
        }
    }

    pub(crate) fn handle_cell_right_click(
        &mut self,
        row: usize,
        column: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        window.prevent_default();
        cx.stop_propagation();
        cx.emit(TableViewEvent::CellRightClicked {
            row,
            column,
            position,
        });
    }
}
