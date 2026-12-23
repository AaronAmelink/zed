use crate::types::TableCell;
use gpui::{AnyElement, Entity, Hsla};
use std::ops::Range;
use ui::{ColumnWidthConfig, ResizableColumnsState, Table, UncheckedTableRow, div, prelude::*};

use crate::{
    Highlight, TableView,
    settings::RowRenderMechanism,
    types::{AnyColumn, DataCellId, DisplayCellId, DisplayRow},
};

impl TableView {
    pub(crate) fn create_table(
        &self,
        current_widths: &Entity<ResizableColumnsState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row_count = self.engine.d2d_mapping().visible_row_count();
        let cols = current_widths.read(cx).cols();
        let mut headers = Vec::with_capacity(cols);

        headers.push(self.create_row_identifier_header(cx));

        for i in 0..(cols - 1) {
            let header_text = self
                .engine
                .contents
                .headers
                .get(AnyColumn(i))
                .and_then(|h| h.display_value().cloned())
                .unwrap_or_else(|| format!("Col {}", i + 1).into());

            headers.push(self.create_header_element_with_sort_button(
                header_text,
                cx,
                AnyColumn::from(i),
            ));
        }

        Table::new(cols)
            .interactable(&self.table_interaction_state)
            .width_config(ColumnWidthConfig::Resizable(current_widths.clone()))
            .header(headers)
            .disable_base_style()
            .pin_cols(1)
            .column_fit_handles({
                let view = cx.entity();
                move |column, window, cx| {
                    // The first column of the grid holds the row numbers.
                    if let Some(column) = column.checked_sub(1) {
                        view.update(cx, |this, cx| this.fit_column(column, window, cx));
                    }
                }
            })
            .map(|table| {
                let row_identifier_text_color = cx.theme().colors().editor_line_number;
                match self.settings.rendering_with {
                    RowRenderMechanism::VariableList => {
                        table.variable_row_height_list(row_count, self.list_state.clone(), {
                            cx.processor(move |this, display_row: usize, _window, cx| {
                                this.performance_metrics.rendered_indices.push(display_row);
                                // The mapping may be transiently stale while a filter/sort task is in-flight. Return an empty row rather than panicking
                                Self::render_single_table_row(
                                    this,
                                    cols,
                                    DisplayRow(display_row),
                                    row_identifier_text_color,
                                    this.row_height,
                                    cx,
                                )
                                .unwrap_or_default()
                            })
                        })
                    }
                    RowRenderMechanism::UniformList => {
                        table.uniform_list("tabular-data-table", row_count, {
                            cx.processor(move |this, range: Range<usize>, _window, cx| {
                                this.performance_metrics
                                    .rendered_indices
                                    .extend(range.clone());

                                let row_height = this.row_height;
                                range
                                    .filter_map(|display_index| {
                                        Self::render_single_table_row(
                                            this,
                                            cols,
                                            DisplayRow(display_index),
                                            row_identifier_text_color,
                                            row_height,
                                            cx,
                                        )
                                    })
                                    .collect()
                            })
                        })
                    }
                }
            })
            .into_any_element()
    }

    /// Render a single table row
    ///
    /// Used both by UniformList and VariableRowHeightList
    fn render_single_table_row(
        this: &TableView,
        cols: usize,
        display_row: DisplayRow,
        row_identifier_text_color: Hsla,
        row_height: Pixels,
        cx: &Context<TableView>,
    ) -> Option<UncheckedTableRow<AnyElement>> {
        // Get the actual row index from our sorted indices
        let data_row = this.engine.d2d_mapping().get_data_row(display_row)?;
        let row = this.engine.contents.get_row(data_row)?;

        let selection_bounds = this.selection_bounds();

        let mut elements = Vec::with_capacity(cols);
        let row_identifier = this.create_row_identifier_cell(display_row, data_row, cx)?;
        let row_background = this
            .highlights
            .rows
            .get(&data_row.0)
            .and_then(|highlight| highlight_background(*highlight, cx));
        elements.push(match row_background {
            Some(color) => div()
                .size_full()
                .bg(color)
                .child(row_identifier)
                .into_any_element(),
            None => row_identifier,
        });

        // Remaining columns: actual table data
        for col in (0..this.engine.contents.number_of_cols).map(AnyColumn) {
            let table_cell = row.expect_get(col);

            if let Some(embedded) = this
                .embedded_cell
                .as_ref()
                .filter(|cell| cell.row == data_row.0 && cell.column == col.0)
            {
                elements.push(
                    div()
                        .debug_selector(|| "table-embedded-cell".into())
                        .size_full()
                        .h(row_height)
                        .flex()
                        .items_center()
                        .px_0p5()
                        .border_1()
                        .border_color(cx.theme().colors().border_focused)
                        .bg(cx.theme().colors().editor_background)
                        .child(embedded.view.clone())
                        .into_any_element(),
                );
                continue;
            }

            // TODO: Introduce `<null>` cell type
            let cell_content = table_cell.display_value().cloned().unwrap_or_default();

            let display_cell_id = DisplayCellId::new(display_row, col);
            let data_cell_id = DataCellId::new(data_row, col);

            let is_in_selection =
                selection_bounds
                    .as_ref()
                    .is_some_and(|(row_range, col_range)| {
                        row_range.contains(&display_row.0) && col_range.contains(&col.0)
                    });

            let is_focus_cell = this
                .selection
                .as_ref()
                .is_some_and(|selection| selection.focus == data_cell_id);

            let row_highlight = this.highlights.rows.get(&data_row.0).copied();
            let cell_highlight = this.highlights.cells.get(&(data_row.0, col.0)).copied();
            let has_highlight =
                |highlight| row_highlight == Some(highlight) || cell_highlight == Some(highlight);

            let position = (data_row.0, col.0);
            let cell_bg = if this.active_search_match == Some(position) {
                Some(cx.theme().colors().search_active_match_background)
            } else if is_focus_cell {
                Some(cx.theme().colors().element_selected)
            } else if is_in_selection {
                Some(cx.theme().colors().element_hover)
            } else if this.search_matches.contains(&position) {
                Some(cx.theme().colors().search_match_background)
            } else {
                cell_highlight
                    .and_then(|highlight| highlight_background(highlight, cx))
                    .or_else(|| {
                        row_highlight.and_then(|highlight| highlight_background(highlight, cx))
                    })
            };

            let cell = div()
                .size_full()
                .when(has_highlight(Highlight::Deleted), |div| div.line_through())
                .when(has_highlight(Highlight::Placeholder), |div| {
                    div.text_color(cx.theme().colors().text_muted)
                })
                .when(
                    !this.settings.multiline_cells_effectively_enabled(),
                    |div| {
                        div.whitespace_nowrap()
                            .text_ellipsis()
                            .h(row_height)
                            .overflow_hidden()
                    },
                )
                .child(TableView::create_selectable_cell(
                    display_cell_id,
                    data_cell_id,
                    cell_content,
                    this.settings.vertical_alignment,
                    this.has_custom_mouse_actions,
                    cx,
                ));

            elements.push(
                div()
                    .size_full()
                    .when_some(cell_bg, |div, color| div.bg(color))
                    .debug_selector(move || format!("table-cell-{}-{}", data_row.0, col.0))
                    .when(this.settings.show_debug_info, |parent| {
                        parent.child(div().text_color(row_identifier_text_color).child(
                            match table_cell {
                                TableCell::Real { position: pos, .. } => {
                                    let slv = pos.start.timestamp().value;
                                    let so = pos.start.offset;
                                    let elv = pos.end.timestamp().value;
                                    let eo = pos.end.offset;
                                    format!("Pos {so}(L{slv})-{eo}(L{elv})")
                                }
                                TableCell::Virtual => "Virtual cell".into(),
                                TableCell::Generated(_) => "Generated cell".into(),
                            },
                        ))
                    })
                    .child(cell)
                    .into_any_element(),
            );
        }

        Some(elements)
    }
}

fn highlight_background(highlight: Highlight, cx: &App) -> Option<Hsla> {
    let status = cx.theme().status();
    match highlight {
        Highlight::Modified => Some(status.modified_background),
        Highlight::Created => Some(status.created_background),
        Highlight::Deleted => Some(status.deleted_background),
        Highlight::Placeholder => None,
    }
}
