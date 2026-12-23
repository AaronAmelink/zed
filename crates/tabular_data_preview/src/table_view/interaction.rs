//! What a producer of editable content needs: mouse events, an input inside a cell, and control
//! over selection, sorting and filtering.

use gpui::{AnyView, Context, EventEmitter, Pixels, Point, Window};
use ui::SharedString;

use super::{CellSelection, TableView};
use crate::{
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
        let Some((rows, columns)) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.display_bounds(mapping))
        else {
            return Vec::new();
        };
        rows.filter_map(|row| mapping.get_data_row(DisplayRow(row)))
            .flat_map(|row| columns.clone().map(move |column| (row.0, column)))
            .collect()
    }

    /// How many rows and columns are selected.
    pub fn selection_size(&self) -> Option<(usize, usize)> {
        let (rows, columns) = self
            .selection
            .as_ref()?
            .display_bounds(self.engine.d2d_mapping())?;
        Some((rows.count(), columns.count()))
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
