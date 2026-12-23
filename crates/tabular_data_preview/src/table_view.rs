//! The reusable tabular-data viewer component.
//!
//! `TableView` owns the [`TableDataEngine`] (client-side filter/sort + display-to-data mapping)
//! and all of the grid rendering over `ui::Table`.
//!
//! It is deliberately source-agnostic: it renders whatever [`TableLikeContent`] it is handed
//! via [`TableView::set_contents`], whether that content comes from the CSV parser or from some
//! other producer (e.g. a database result set).

use std::{
    collections::{BTreeSet, HashMap},
    ops::RangeInclusive,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    App, AppContext, Entity, FocusHandle, Focusable, ListAlignment, ListState, MouseDownEvent,
    Point, Task, Window,
};
use ui::{
    AbsoluteLength, ResizableColumnsState, SharedString, TableInteractionState,
    TableResizeBehavior, prelude::*, table_row::TableRow,
};

use crate::{
    ClearSelection, ExtendSelection, MoveFocusedCell, MoveUnit, NavigationDirection,
    settings::TableViewSettings,
    table_data_engine::{DisplayToDataMapping, TableDataEngine},
    types::{AnyColumn, DataCellId, DataRow, DisplayRow, LineNumber, TableCell, TableLikeContent},
};

mod column_widths;
mod interaction;

pub use interaction::TableViewEvent;

/// A way to set a row or cell apart from the others.
#[cfg(any(test, feature = "test-support"))]
use crate::table_data_engine::sorting_by_column::{AppliedSorting, SortDirection};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Highlight {
    Modified,
    Created,
    Deleted,
    /// Text that stands in for a value the cell doesn't have.
    Placeholder,
}

/// Rows and cells to set apart, by data index.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Highlights {
    pub rows: HashMap<usize, Highlight>,
    /// Keyed by row and column.
    pub cells: HashMap<(usize, usize), Highlight>,
}

/// The keyboard cursor: which cell is currently focused for navigation.
/// Both fields are stored in data-space so the selection survives sort/filter changes.
/// In single-cell navigation, `anchor == focus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellSelection {
    pub anchor: DataCellId,
    pub focus: DataCellId,
}

impl CellSelection {
    pub fn new(anchor: DataCellId, focus: DataCellId) -> Self {
        Self { anchor, focus }
    }

    pub fn single_cell(cell: DataCellId) -> Self {
        Self {
            anchor: cell,
            focus: cell,
        }
    }

    pub fn is_single_cell(&self) -> bool {
        self.anchor == self.focus
    }

    /// Returns display-space bounding box `(min_display_row..=max_display_row, min_col..=max_col)` if both anchor and focus are visible.
    pub fn display_bounds(
        &self,
        d2d: &DisplayToDataMapping,
    ) -> Option<(RangeInclusive<usize>, RangeInclusive<usize>)> {
        let anchor_row = d2d.get_display_row(self.anchor.row)?.0;
        let focus_row = d2d.get_display_row(self.focus.row)?.0;
        let min_row = anchor_row.min(focus_row);
        let max_row = anchor_row.max(focus_row);
        let min_col = self.anchor.col.0.min(self.focus.col.0);
        let max_col = self.anchor.col.0.max(self.focus.col.0);
        Some((min_row..=max_row, min_col..=max_col))
    }
}

#[derive(Debug, Default)]
pub struct PerformanceMetrics {
    /// Map of timing metrics with their duration and measurement time.
    pub timings: HashMap<&'static str, (Duration, Instant)>,
    /// List of display indices that were rendered in the current frame.
    pub rendered_indices: Vec<usize>,
}

impl PerformanceMetrics {
    pub fn record<F, R>(&mut self, name: &'static str, mut f: F) -> R
    where
        F: FnMut() -> R,
    {
        let start_time = Instant::now();
        let ret = f();
        let duration = start_time.elapsed();
        self.timings.insert(name, (duration, Instant::now()));
        ret
    }

    /// Displays all metrics sorted A-Z in format: `{name}: {took}ms {ago}s ago`
    pub fn display(&self) -> String {
        let mut metrics = self.timings.iter().collect::<Vec<_>>();
        metrics.sort_by_key(|&(name, _)| *name);
        metrics
            .iter()
            .map(|(name, (duration, time))| {
                let took = duration.as_secs_f32() * 1000.;
                let ago = time.elapsed().as_secs();
                format!("{name}: {took:.3}ms {ago}s ago")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub struct TableView {
    pub(crate) engine: TableDataEngine,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) table_interaction_state: Entity<TableInteractionState>,
    pub(crate) column_widths: Entity<ResizableColumnsState>,
    /// Background task computing the display-to-data mapping after a filter/sort change.
    /// Stored here so that a new change cancels the previous in-flight computation.
    pub(crate) filter_sort_task: Option<Task<()>>,
    pub(crate) settings: TableViewSettings,
    /// Performance metrics for debugging and monitoring grid operations.
    pub(crate) performance_metrics: PerformanceMetrics,
    pub(crate) list_state: ListState,
    /// Cached row height, refreshed from the actual text line height on every render.
    /// Used to size not-yet-rendered rows for the scrollbar without a full `.measure_all()`
    /// pass, so it tracks the real row height instead of a hardcoded guess.
    pub(crate) row_height: Pixels,
    /// Whether the producer feeding this view is currently computing content. While set, the grid
    /// shows a loading indicator instead of the (stale or empty) table.
    pub(crate) is_loading: bool,
    /// The keyboard navigation cursor. `None` until the user first navigates.
    pub(crate) selection: Option<CellSelection>,
    selection_enabled: bool,
    pub(crate) highlights: Highlights,
    fits_initial_widths: bool,
    needs_width_fit: bool,
    /// A column that is wider while a cell of it holds a view, and its width before that.
    widened_column: Option<(usize, Pixels)>,
    pub(crate) has_custom_mouse_actions: bool,
    pub(crate) header_tooltips: Vec<Vec<SharedString>>,
    pub(crate) embedded_cell: Option<interaction::EmbeddedCell>,
    is_selecting_rows: bool,
}

impl TableView {
    pub fn new(window: &Window, cx: &mut Context<Self>) -> Self {
        let contents = TableLikeContent::default();
        let table_interaction_state = cx.new(|cx| {
            TableInteractionState::new(cx).with_custom_scrollbar(ui::Scrollbars::for_settings::<
                editor::EditorSettingsScrollbarProxy,
            >())
        });
        let row_height = window.pixel_snap(window.line_height());

        Self {
            engine: TableDataEngine::default(),
            focus_handle: cx.focus_handle(),
            table_interaction_state,
            column_widths: cx.new(|_cx| {
                ResizableColumnsState::new(
                    1,
                    vec![AbsoluteLength::Pixels(px(150.))],
                    vec![TableResizeBehavior::Resizable],
                )
            }),
            filter_sort_task: None,
            settings: TableViewSettings::default(),
            performance_metrics: PerformanceMetrics::default(),
            list_state: gpui::ListState::new(contents.rows.len(), ListAlignment::Top, px(1.))
                .with_uniform_item_height(row_height + px(1.0)),
            row_height,
            is_loading: false,
            selection: None,
            selection_enabled: cfg!(any(test, debug_assertions)),
            highlights: Highlights::default(),
            fits_initial_widths: false,
            needs_width_fit: false,
            widened_column: None,
            has_custom_mouse_actions: false,
            header_tooltips: Vec::new(),
            embedded_cell: None,
            is_selecting_rows: false,
        }
    }

    /// Turns on cell selection, which is otherwise limited to debug builds.
    pub fn enable_selection(&mut self) {
        self.selection_enabled = true;
    }

    /// Puts the cursor on the first visible cell unless there already is a selection.
    pub fn ensure_selection(&mut self, cx: &mut Context<Self>) {
        if self.selection.is_none()
            && self.engine.contents.number_of_cols > 0
            && let Some(row) = self.engine.d2d_mapping().get_data_row(DisplayRow(0))
        {
            self.selection = Some(CellSelection::single_cell(DataCellId::new(
                row,
                AnyColumn(0),
            )));
            cx.notify();
        }
    }

    /// Shrinks the selection to the cell the cursor is on.
    pub fn collapse_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            selection.anchor = selection.focus;
            cx.notify();
        }
    }

    /// The row and column of the cell the cursor is on, as indices into the contents.
    pub fn focused_cell(&self) -> Option<(usize, usize)> {
        let focus = self.selection?.focus;
        self.engine.d2d_mapping().get_display_row(focus.row)?;
        Some((focus.row.0, focus.col.0))
    }

    /// Replaces the text of cells given by row and column, leaving the scroll position and the
    /// order of rows as is.
    pub fn set_cell_texts(
        &mut self,
        texts: impl IntoIterator<Item = (usize, usize, SharedString)>,
        cx: &mut Context<Self>,
    ) {
        let contents = Arc::make_mut(&mut self.engine.contents);
        let column_count = contents.number_of_cols;
        let mut changed_rows = BTreeSet::new();
        for (row, column, text) in texts {
            let Some(cells) = contents.rows.get_mut(row) else {
                continue;
            };
            let mut edited_cells = cells.as_slice().to_vec();
            let Some(cell) = edited_cells.get_mut(column) else {
                continue;
            };
            if cell.display_value() == Some(&text) {
                continue;
            }
            *cell = TableCell::Generated(text);
            *cells = TableRow::from_vec(edited_cells, column_count);
            changed_rows.insert(row);
        }
        if changed_rows.is_empty() {
            return;
        }
        self.engine.calculate_available_filters();
        for row in changed_rows {
            if let Some(DisplayRow(display_row)) =
                self.engine.d2d_mapping().get_display_row(DataRow(row))
            {
                self.list_state.splice(display_row..display_row + 1, 1);
            }
        }
        cx.notify();
    }

    /// Replaces the rows that stay below the others, whatever the sorting and filtering.
    pub fn set_trailing_rows(&mut self, rows: Vec<TableRow<TableCell>>, cx: &mut Context<Self>) {
        let previous_count = self.engine.trailing_rows;
        if previous_count == 0 && rows.is_empty() {
            return;
        }
        let contents = Arc::make_mut(&mut self.engine.contents);
        let first = contents.rows.len().saturating_sub(previous_count);
        contents.rows.truncate(first);
        contents.line_numbers.truncate(first);
        self.engine.trailing_rows = rows.len();
        contents
            .line_numbers
            .extend((first..first + rows.len()).map(|row| LineNumber::Line(row + 1)));
        contents.rows.extend(rows);
        let end = contents.rows.len();
        self.engine.calculate_available_filters();
        self.engine.d2d_mapping_mut().set_trailing_rows(first..end);
        self.rows_changed(cx);
    }

    /// Turns the trailing rows into ordinary rows where they are.
    pub fn settle_trailing_rows(&mut self) {
        self.engine.trailing_rows = 0;
    }

    /// Removes rows by data index, which renumbers the rows after them.
    pub fn remove_rows(&mut self, removed: &BTreeSet<usize>, cx: &mut Context<Self>) {
        if removed.is_empty() {
            return;
        }
        let selected_display_row = self.focused_display_row();
        let contents = Arc::make_mut(&mut self.engine.contents);
        for &row in removed.iter().rev() {
            if row < contents.rows.len() {
                contents.rows.remove(row);
            }
            if row < contents.line_numbers.len() {
                contents.line_numbers.remove(row);
            }
        }
        self.engine.calculate_available_filters();
        self.engine.d2d_mapping_mut().remove_rows(removed);
        if let Some(selection) = self.selection {
            // The indices in the selection may now name other rows.
            self.selection = None;
            self.select_display_row(selected_display_row, selection.focus.col);
        }
        self.rows_changed(cx);
    }

    /// Replaces the rows with more or newer ones of the same columns. Unlike
    /// [`Self::set_contents`], this keeps the selection and the scroll position.
    pub fn replace_rows(&mut self, rows: Vec<TableRow<TableCell>>, cx: &mut Context<Self>) {
        let contents = Arc::make_mut(&mut self.engine.contents);
        contents.line_numbers = (1..=rows.len()).map(LineNumber::Line).collect();
        contents.rows = rows;
        self.engine.trailing_rows = 0;
        self.filter_sort_task = None;
        self.engine.calculate_available_filters();
        self.engine.set_d2d_mapping(DisplayToDataMapping::compute(
            &self.engine.contents,
            &self.engine.filter_stack,
            self.engine.applied_sorting,
        ));
        self.sync_column_widths(cx);
        self.rows_changed(cx);
    }

    /// Updates what depends on which rows are shown.
    fn rows_changed(&mut self, cx: &mut Context<Self>) {
        let visible_rows = self.engine.d2d_mapping().visible_row_count();
        let scroll_top = self.list_state.logical_scroll_top();
        self.list_state
            .reset_with_uniform_height(visible_rows, self.row_height + px(1.0));
        self.list_state.scroll_to(scroll_top);
        if let Some(selection) = self.selection {
            let is_shown = |row| self.engine.d2d_mapping().get_display_row(row).is_some();
            if !is_shown(selection.focus.row) {
                self.selection = None;
                self.select_display_row(visible_rows.checked_sub(1), selection.focus.col);
            } else if !is_shown(selection.anchor.row) {
                self.selection = Some(CellSelection::single_cell(selection.focus));
            }
        }
        cx.notify();
    }

    fn focused_display_row(&self) -> Option<usize> {
        let focus = self.selection?.focus;
        Some(self.engine.d2d_mapping().get_display_row(focus.row)?.0)
    }

    /// Selects a cell by display position, clamped to the rows that are shown.
    fn select_display_row(&mut self, display_row: Option<usize>, column: AnyColumn) {
        let mapping = self.engine.d2d_mapping();
        let last_row = mapping.visible_row_count().checked_sub(1);
        if let Some((display_row, last_row)) = display_row.zip(last_row)
            && let Some(row) = mapping.get_data_row(DisplayRow(display_row.min(last_row)))
        {
            self.selection = Some(CellSelection::single_cell(DataCellId::new(row, column)));
        }
    }

    /// Puts the cursor on a cell and scrolls to it.
    pub fn select_cell(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(DisplayRow(display_row)) = self.engine.d2d_mapping().get_display_row(DataRow(row))
        else {
            return;
        };
        self.selection = Some(CellSelection::single_cell(DataCellId::new(
            DataRow(row),
            AnyColumn(column),
        )));
        self.scroll_to_reveal_row(display_row, NavigationDirection::Down);
        self.scroll_to_reveal_column(column, window, cx);
        cx.notify();
    }

    /// The data indices of the rows that the selection touches, in the order shown.
    pub fn selected_rows(&self) -> Vec<usize> {
        let mapping = self.engine.d2d_mapping();
        let Some((rows, _)) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.display_bounds(mapping))
        else {
            return Vec::new();
        };
        rows.filter_map(|row| Some(mapping.get_data_row(DisplayRow(row))?.0))
            .collect()
    }

    /// The data indices of all rows that pass the filters, in the order shown.
    pub fn visible_rows(&self) -> Vec<usize> {
        let mapping = self.engine.d2d_mapping();
        (0..mapping.visible_row_count())
            .filter_map(|row| Some(mapping.get_data_row(DisplayRow(row))?.0))
            .collect()
    }

    /// Does what clicking a column's sort button does, for tests that have no mouse.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sort_descending(&mut self, column: usize, cx: &mut Context<Self>) {
        self.engine.applied_sorting = Some(AppliedSorting {
            col_idx: AnyColumn(column),
            direction: SortDirection::Desc,
        });
        self.apply_filter_sort(cx);
    }

    pub fn set_highlights(&mut self, highlights: Highlights, cx: &mut Context<Self>) {
        if self.highlights != highlights {
            self.highlights = highlights;
            cx.notify();
        }
    }

    /// The text of the selected cells. Several cells are formatted as tab-separated values.
    pub fn selected_text(&self) -> Option<String> {
        let (rows, columns) = self
            .selection
            .as_ref()?
            .display_bounds(self.engine.d2d_mapping())?;
        self.cells_text(rows, columns)
    }

    /// The text of every row that the selection touches, as tab-separated values.
    pub fn selected_rows_text(&self) -> Option<String> {
        let (rows, _) = self
            .selection
            .as_ref()?
            .display_bounds(self.engine.d2d_mapping())?;
        let last_column = self.engine.contents.number_of_cols.checked_sub(1)?;
        self.cells_text(rows, 0..=last_column)
    }

    fn cells_text(
        &self,
        rows: RangeInclusive<usize>,
        columns: RangeInclusive<usize>,
    ) -> Option<String> {
        let cell_text = |row: usize, column: usize| {
            let data_row = self.engine.d2d_mapping().get_data_row(DisplayRow(row))?;
            let cell = self
                .engine
                .contents
                .get_row(data_row)?
                .get(AnyColumn(column))?;
            Some(cell.display_value().cloned().unwrap_or_default())
        };
        if rows.start() == rows.end() && columns.start() == columns.end() {
            return cell_text(*rows.start(), *columns.start()).map(|text| text.to_string());
        }

        let mut writer = csv::WriterBuilder::new()
            .delimiter(b'\t')
            .from_writer(Vec::new());
        for row in rows {
            let cells = columns
                .clone()
                .map(|column| cell_text(row, column))
                .collect::<Option<Vec<_>>>()?;
            writer
                .write_record(cells.iter().map(AsRef::<str>::as_ref))
                .ok()?;
        }
        String::from_utf8(writer.into_inner().ok()?).ok()
    }

    /// Replace the data shown by the grid. Recomputes filter menus and column widths, kicks off the
    /// display-to-data recomputation, and clears the loading state.
    pub fn set_contents(&mut self, contents: TableLikeContent, cx: &mut Context<Self>) {
        self.engine.set_contents(contents);
        // The old mapping may reference rows removed by this change. Clear it immediately
        // rather than leaving the list showing stale rows until the background task below
        // recomputes the mapping.
        self.list_state
            .reset_with_uniform_height(0, self.row_height + px(1.0));
        self.sync_column_widths(cx);
        self.needs_width_fit = self.fits_initial_widths;
        self.widened_column = None;
        self.is_loading = false;
        self.apply_filter_sort(cx);
    }

    /// Toggle the loading indicator (shown while a producer computes new content).
    pub fn set_loading(&mut self, is_loading: bool, cx: &mut Context<Self>) {
        self.is_loading = is_loading;
        cx.notify();
    }

    pub(crate) fn sync_column_widths(&self, cx: &mut Context<Self>) {
        // plus 1 for the row identifier column
        let cols = self.engine.contents.headers.cols() + 1;
        let line_number_width = self.calculate_row_identifier_column_width();

        let mut widths: Vec<AbsoluteLength> = vec![AbsoluteLength::Pixels(px(150.)); cols];
        widths[0] = AbsoluteLength::Pixels(px(line_number_width));

        let mut resize_behaviors =
            vec![TableResizeBehavior::MinSize(column_widths::MIN_COLUMN_REMS); cols];
        resize_behaviors[0] = TableResizeBehavior::None;

        self.column_widths.update(cx, |state, _cx| {
            if state.cols() != cols {
                *state = ResizableColumnsState::new(cols, widths, resize_behaviors);
            } else {
                state.set_column_configuration(
                    0,
                    AbsoluteLength::Pixels(px(line_number_width)),
                    TableResizeBehavior::None,
                );
            }
        });
    }

    pub fn clear_filters(&mut self, col: AnyColumn, cx: &mut Context<Self>) {
        self.engine.clear_filters_for_col(col);
        self.apply_filter_sort(cx);
    }

    pub fn toggle_filter(
        &mut self,
        col: AnyColumn,
        value: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = self.engine.toggle_filter(col, value) {
            log::error!("Failed to toggle filter: {err}");
            return;
        }
        self.apply_filter_sort(cx);
    }

    /// Spawns a background task to recompute the display-to-data mapping after a filter or sort
    /// change. Storing the task cancels any previous in-flight computation automatically.
    pub(crate) fn apply_filter_sort(&mut self, cx: &mut Context<Self>) {
        let contents = self.engine.sortable_contents();
        let filter_stack = self.engine.filter_stack.clone();
        let sorting = self.engine.applied_sorting;

        self.filter_sort_task = Some(cx.spawn(async move |this, cx| {
            let mapping = cx
                .background_spawn(async move {
                    DisplayToDataMapping::compute(&contents, &filter_stack, sorting)
                })
                .await;

            this.update(cx, |view, cx| {
                view.engine.set_d2d_mapping(mapping);
                // Trailing rows may have come or gone while the mapping was computed.
                if view.engine.trailing_rows > 0 {
                    let end = view.engine.contents.rows.len();
                    let first = end.saturating_sub(view.engine.trailing_rows);
                    view.engine.d2d_mapping_mut().set_trailing_rows(first..end);
                }
                let visible_rows = view.engine.d2d_mapping().visible_row_count();
                // Uses the row height measured on the last render. Cheaper than a full
                // `.measure_all()` pass; exact row heights are re-measured on scrolling.
                view.list_state
                    .reset_with_uniform_height(visible_rows, view.row_height + px(1.0));
                cx.notify();
            })
            .ok();
        }));
    }

    #[inline]
    pub(crate) fn is_selection_enabled(&self) -> bool {
        self.selection_enabled
    }

    pub(crate) fn move_focused_cell(
        &mut self,
        action: &MoveFocusedCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate(action.direction, action.unit, false, window, cx);
    }

    pub(crate) fn extend_selection(
        &mut self,
        action: &ExtendSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate(action.direction, action.unit, true, window, cx);
    }

    fn navigate(
        &mut self,
        direction: NavigationDirection,
        unit: MoveUnit,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selection_enabled() {
            return;
        }

        let row_count = self.engine.d2d_mapping().visible_row_count();
        let column_count = self.engine.contents.number_of_cols;

        if row_count == 0 || column_count == 0 {
            return;
        }

        let (anchor, (current_row, current_col)) = match self.selection.as_ref() {
            Some(selection) => {
                let focus_pos = self
                    .engine
                    .d2d_mapping()
                    .get_display_row(selection.focus.row)
                    .map(|r| (r.0, selection.focus.col.0))
                    .unwrap_or((0, 0));
                (selection.anchor, focus_pos)
            }
            None => {
                let Some(initial_row) = self.engine.d2d_mapping().get_data_row(DisplayRow(0))
                else {
                    return;
                };
                let initial_cell = DataCellId::new(initial_row, AnyColumn(0));
                (initial_cell, (0, 0))
            }
        };

        let (new_row, new_column) = if self.selection.is_none() && !extend && unit == MoveUnit::Cell
        {
            // First single-cell move initializes focus at (0, 0) without skipping
            (0, 0)
        } else {
            self.compute_move((current_row, current_col), direction, unit, cx)
        };

        let Some(new_data_row) = self.engine.d2d_mapping().get_data_row(DisplayRow(new_row)) else {
            return;
        };
        let new_cell = DataCellId::new(new_data_row, AnyColumn(new_column));

        self.selection = Some(if extend {
            CellSelection::new(anchor, new_cell)
        } else {
            CellSelection::single_cell(new_cell)
        });

        self.scroll_to_reveal_row(new_row, direction);
        self.scroll_to_reveal_column(new_column, window, cx);
        cx.notify();
    }

    pub fn clear_selection(
        &mut self,
        _: &ClearSelection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selection_enabled() {
            return;
        }

        if self.selection.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn handle_cell_mouse_down(
        &mut self,
        cell: DataCellId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selection_enabled() {
            return;
        }

        self.focus_handle.focus(window, cx);
        // Otherwise the table's scroll container takes the focus after this.
        window.prevent_default();
        self.is_selecting_rows = false;
        if self.has_custom_mouse_actions && event.click_count == 2 {
            cx.emit(TableViewEvent::CellDoubleClicked {
                row: cell.row.0,
                column: cell.col.0,
            });
        }
        let anchor = if event.modifiers.shift {
            self.selection.map(|sel| sel.anchor).unwrap_or(cell)
        } else {
            cell
        };
        self.selection = Some(CellSelection::new(anchor, cell));
        cx.notify();
    }

    pub(crate) fn handle_cell_mouse_move(&mut self, cell: DataCellId, cx: &mut Context<Self>) {
        // Dragging a column divider passes over cells.
        if !self.is_selection_enabled() || cx.has_active_drag() {
            return;
        }
        if self.is_selecting_rows {
            cx.emit(TableViewEvent::RowNumberClicked {
                row: cell.row.0,
                shift: true,
            });
            return;
        }

        if let Some(selection) = &mut self.selection {
            if selection.focus != cell {
                selection.focus = cell;
                cx.notify();
            }
        }
    }

    pub(crate) fn scroll_to_reveal_row(&self, row: usize, direction: NavigationDirection) {
        let row_count = self.engine.d2d_mapping().visible_row_count();
        if row_count == 0 {
            return;
        }

        match direction {
            NavigationDirection::Down => {
                // When moving down, reveal row + 1 (if not already at the end) so that the focused
                // cell isn't obscured by the bottom border or horizontal scrollbar overlay.
                let reveal_row = (row + 1).min(row_count.saturating_sub(1));
                self.list_state.scroll_to_reveal_item(reveal_row);
            }
            NavigationDirection::Up => {
                // When moving up, reveal row - 1 (if not at top) for top peek cushion.
                let reveal_row = row.saturating_sub(1);
                self.list_state.scroll_to_reveal_item(reveal_row);
            }
            NavigationDirection::Left | NavigationDirection::Right => {
                self.list_state.scroll_to_reveal_item(row);
            }
        }
    }

    pub(crate) fn compute_move(
        &self,
        current: (usize, usize),
        direction: NavigationDirection,
        unit: MoveUnit,
        _cx: &App,
    ) -> (usize, usize) {
        let row_count = self.engine.d2d_mapping().visible_row_count();
        let column_count = self.engine.contents.number_of_cols;
        let (row, column) = current;

        let item_height = self.row_height + px(1.0);
        let viewport_height = self.list_state.viewport_bounds().size.height;
        let visible_rows = if item_height > px(0.) && viewport_height > px(0.) {
            (viewport_height / item_height).floor() as usize
        } else {
            1
        };
        // 1 row of context overlap: moving by (visible_rows - 2) ensures that
        // jumping from an edge leaves exactly 1 row of context, perfectly matching the 1-row reveal cushion.
        let page_rows = visible_rows.saturating_sub(2).max(1);

        match direction {
            NavigationDirection::Up => {
                let delta = match unit {
                    MoveUnit::Cell => 1,
                    MoveUnit::Page => page_rows,
                    MoveUnit::Edge => row,
                };
                (row.saturating_sub(delta), column)
            }
            NavigationDirection::Down => {
                let delta = match unit {
                    MoveUnit::Cell => 1,
                    MoveUnit::Page => page_rows,
                    MoveUnit::Edge => row_count.saturating_sub(1).saturating_sub(row),
                };
                ((row + delta).min(row_count.saturating_sub(1)), column)
            }
            NavigationDirection::Left => {
                let delta = match unit {
                    MoveUnit::Cell | MoveUnit::Page => 1,
                    MoveUnit::Edge => column,
                };
                (row, column.saturating_sub(delta))
            }
            NavigationDirection::Right => {
                let delta = match unit {
                    MoveUnit::Cell | MoveUnit::Page => 1,
                    MoveUnit::Edge => column_count.saturating_sub(1).saturating_sub(column),
                };
                (row, (column + delta).min(column_count.saturating_sub(1)))
            }
        }
    }

    pub(crate) fn scroll_to_reveal_column(&self, column_index: usize, window: &Window, cx: &App) {
        let handle = self
            .table_interaction_state
            .read(cx)
            .horizontal_scroll_handle
            .clone();

        let widths_state = self.column_widths.read(cx);
        let total_cols = widths_state.cols();
        if total_cols <= 1 || column_index + 2 > total_cols {
            return;
        }

        let rem_size = window.rem_size();
        let peek_padding = px(20.0);

        let left_px = widths_state.pinned_width(column_index + 1, rem_size)
            - widths_state.pinned_width(1, rem_size);
        let right_px = widths_state.pinned_width(column_index + 2, rem_size)
            - widths_state.pinned_width(1, rem_size);

        let scroll_x = -handle.offset().x;
        let viewport_width = handle.bounds().size.width;

        if left_px < scroll_x {
            handle.set_offset(Point::new(-left_px, px(0.)));
        } else if right_px + peek_padding > scroll_x + viewport_width {
            let target = (right_px + peek_padding) - viewport_width;
            handle.set_offset(Point::new(-target, px(0.)));
        }
    }
}

impl Focusable for TableView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{Action, TestAppContext, VisualTestContext};

    use super::*;
    use crate::types::{DataRow, TableCell, TableLikeContent};
    use ui::table_row::TableRow;

    fn setup_test_view(
        cx: &mut TestAppContext,
        rows: usize,
        cols: usize,
    ) -> (Entity<TableView>, &mut VisualTestContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
        });

        cx.add_window_view(|window, cx| {
            let mut view = TableView::new(window, cx);
            let mut contents = TableLikeContent::default();
            contents.number_of_cols = cols;
            contents.headers = TableRow::from_vec(
                (0..cols)
                    .map(|i| TableCell::Generated(format!("col_{i}").into()))
                    .collect(),
                cols,
            );
            for _ in 0..rows {
                let cells: Vec<TableCell> = (0..cols)
                    .map(|_| TableCell::Generated("val".into()))
                    .collect();
                contents.rows.push(TableRow::from_vec(cells, cols));
            }
            view.set_contents(contents, cx);
            view.engine.set_d2d_mapping(DisplayToDataMapping::compute(
                &view.engine.contents,
                &view.engine.filter_stack,
                view.engine.applied_sorting,
            ));
            view
        })
    }

    fn dispatch<A: Action>(view: &Entity<TableView>, action: &A, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            let focus_handle = view.read(cx).focus_handle(cx);
            focus_handle.focus(window, cx);
            focus_handle.dispatch_action(action, window, cx);
        });
    }

    fn selection_bounds(
        view: &Entity<TableView>,
        cx: &VisualTestContext,
    ) -> Option<(RangeInclusive<usize>, RangeInclusive<usize>)> {
        view.read_with(cx, |this, _| {
            this.selection
                .as_ref()?
                .display_bounds(this.engine.d2d_mapping())
        })
    }

    fn selection_cells(
        view: &Entity<TableView>,
        cx: &VisualTestContext,
    ) -> Option<(DataCellId, DataCellId)> {
        view.read_with(cx, |this, _| {
            let selection = this.selection.as_ref()?;
            Some((selection.anchor, selection.focus))
        })
    }

    fn mouse_down_cell(
        view: &Entity<TableView>,
        row: usize,
        col: usize,
        shift: bool,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|window, cx| {
            let event = gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
                ..Default::default()
            };
            view.update(cx, |this, cx| {
                this.handle_cell_mouse_down(
                    DataCellId::new(DataRow(row), AnyColumn(col)),
                    &event,
                    window,
                    cx,
                );
            });
        });
    }

    fn mouse_drag_cell(
        view: &Entity<TableView>,
        row: usize,
        col: usize,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.handle_cell_mouse_move(DataCellId::new(DataRow(row), AnyColumn(col)), cx);
            });
        });
    }

    #[test]
    fn test_cell_selection_display_bounds() {
        let mut d2d = DisplayToDataMapping::default();
        d2d.mapping = Arc::new(HashMap::from([
            (DisplayRow(0), DataRow(5)),
            (DisplayRow(1), DataRow(2)),
            (DisplayRow(2), DataRow(8)),
        ]));

        let selection = CellSelection::new(
            DataCellId::new(DataRow(5), AnyColumn(1)),
            DataCellId::new(DataRow(8), AnyColumn(3)),
        );

        assert_eq!(selection.display_bounds(&d2d), Some((0..=2, 1..=3)));
    }

    #[gpui::test]
    fn test_compute_move_directions_and_edges(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 10, 5);

        view.read_with(cx, |this, cx| {
            use MoveUnit as U;
            use NavigationDirection as N;
            assert_eq!(this.compute_move((0, 0), N::Down, U::Cell, cx), (1, 0));
            assert_eq!(this.compute_move((0, 0), N::Right, U::Cell, cx), (0, 1));
            assert_eq!(this.compute_move((0, 0), N::Up, U::Cell, cx), (0, 0));
            assert_eq!(this.compute_move((0, 0), N::Left, U::Cell, cx), (0, 0));
            assert_eq!(this.compute_move((9, 4), N::Down, U::Cell, cx), (9, 4));
            assert_eq!(this.compute_move((9, 4), N::Right, U::Cell, cx), (9, 4));
            assert_eq!(this.compute_move((3, 2), N::Up, U::Edge, cx), (0, 2));
            assert_eq!(this.compute_move((3, 2), N::Down, U::Edge, cx), (9, 2));
            assert_eq!(this.compute_move((3, 2), N::Left, U::Edge, cx), (3, 0));
            assert_eq!(this.compute_move((3, 2), N::Right, U::Edge, cx), (3, 4));
        });
    }

    #[gpui::test]
    fn test_navigation_and_selection_actions(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 10, 5);

        let cell = |row, column| DataCellId::new(DataRow(row), AnyColumn(column));
        let move_focus = |direction, unit| MoveFocusedCell { direction, unit };
        let extend = |direction, unit| ExtendSelection { direction, unit };

        // 1. First move initializes focus at (0, 0)
        dispatch(
            &view,
            &move_focus(NavigationDirection::Down, MoveUnit::Cell),
            cx,
        );
        assert_eq!(selection_cells(&view, cx), Some((cell(0, 0), cell(0, 0))));

        // 2. Step Down and Right -> single cell focus at (1, 1)
        dispatch(
            &view,
            &move_focus(NavigationDirection::Down, MoveUnit::Cell),
            cx,
        );
        dispatch(
            &view,
            &move_focus(NavigationDirection::Right, MoveUnit::Cell),
            cx,
        );
        assert_eq!(selection_cells(&view, cx), Some((cell(1, 1), cell(1, 1))));

        // 3. Extend selection Down and Right -> bounding box (1..=2, 1..=2)
        dispatch(
            &view,
            &extend(NavigationDirection::Down, MoveUnit::Cell),
            cx,
        );
        dispatch(
            &view,
            &extend(NavigationDirection::Right, MoveUnit::Cell),
            cx,
        );
        assert_eq!(selection_cells(&view, cx), Some((cell(1, 1), cell(2, 2))));
        assert_eq!(selection_bounds(&view, cx), Some((1..=2, 1..=2)));

        // 4. Extend to bottom edge -> bounding box (1..=9, 1..=2)
        dispatch(
            &view,
            &extend(NavigationDirection::Down, MoveUnit::Edge),
            cx,
        );
        assert_eq!(selection_cells(&view, cx), Some((cell(1, 1), cell(9, 2))));
        assert_eq!(selection_bounds(&view, cx), Some((1..=9, 1..=2)));

        // 5. Clear selection
        dispatch(&view, &ClearSelection, cx);
        assert_eq!(selection_bounds(&view, cx), None);
    }

    #[gpui::test]
    fn test_copied_text(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 3, 3);
        view.update(cx, |this, cx| {
            assert_eq!(this.selected_text(), None);
            this.ensure_selection(cx);
            assert_eq!(this.selected_text().as_deref(), Some("val"));
            assert_eq!(
                this.selected_rows_text().as_deref(),
                Some("val\tval\tval\n")
            );
        });

        mouse_drag_cell(&view, 1, 1, cx);
        view.update(cx, |this, cx| {
            assert_eq!(
                this.selected_text().as_deref(),
                Some("val\tval\nval\tval\n")
            );
            this.collapse_selection(cx);
            assert_eq!(this.selected_text().as_deref(), Some("val"));
        });
    }

    #[gpui::test]
    fn test_set_cell_texts(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 3, 2);
        view.update(cx, |this, cx| {
            assert_eq!(this.focused_cell(), None);
            this.ensure_selection(cx);
            assert_eq!(this.focused_cell(), Some((0, 0)));
            this.set_cell_texts([(0, 1, "edited".into()), (9, 9, "ignored".into())], cx);
            assert_eq!(this.selected_rows_text().as_deref(), Some("val\tedited\n"));
        });
    }

    #[gpui::test]
    fn test_trailing_and_removed_rows(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 3, 1);
        let row =
            |text: &str| TableRow::from_vec(vec![TableCell::Generated(text.to_string().into())], 1);
        view.update(cx, |this, cx| {
            this.set_trailing_rows(vec![row("new"), row("newer")], cx);
            assert_eq!(this.visible_rows(), [0, 1, 2, 3, 4]);
            this.apply_filter_sort(cx);
        });
        cx.run_until_parked();
        view.update(cx, |this, cx| {
            assert_eq!(this.visible_rows(), [0, 1, 2, 3, 4]);
            this.ensure_selection(cx);
            this.set_trailing_rows(vec![row("new")], cx);
            assert_eq!(this.visible_rows(), [0, 1, 2, 3]);
            this.settle_trailing_rows();
            this.remove_rows(&BTreeSet::from([0, 2]), cx);
            assert_eq!(this.visible_rows(), [0, 1]);
            assert_eq!(this.focused_cell(), Some((0, 0)));
            assert_eq!(this.selected_text().as_deref(), Some("val"));
        });
    }

    #[gpui::test]
    fn test_mouse_cell_selection_and_drag(cx: &mut TestAppContext) {
        let (view, cx) = setup_test_view(cx, 10, 5);
        let cell = |row, column| DataCellId::new(DataRow(row), AnyColumn(column));

        // 1. Mouse down on (2, 1) creates single cell selection
        mouse_down_cell(&view, 2, 1, false, cx);
        assert_eq!(selection_cells(&view, cx), Some((cell(2, 1), cell(2, 1))));

        // 2. Dragging across to (4, 3) extends focus while preserving anchor
        mouse_drag_cell(&view, 4, 3, cx);
        assert_eq!(selection_cells(&view, cx), Some((cell(2, 1), cell(4, 3))));
        assert_eq!(selection_bounds(&view, cx), Some((2..=4, 1..=3)));

        // 3. Shift+Click on (6, 4) extends selection from current anchor
        mouse_down_cell(&view, 6, 4, true, cx);
        assert_eq!(selection_cells(&view, cx), Some((cell(2, 1), cell(6, 4))));
        assert_eq!(selection_bounds(&view, cx), Some((2..=6, 1..=4)));

        // 4. Click without Shift resets to single cell selection
        mouse_down_cell(&view, 0, 0, false, cx);
        assert_eq!(selection_cells(&view, cx), Some((cell(0, 0), cell(0, 0))));
    }
}
