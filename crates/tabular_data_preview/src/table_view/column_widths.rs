//! Fits columns to what they show, and resizes them from the keyboard.

use gpui::{AbsoluteLength, Context, Font, Hsla, Pixels, TextRun, Window};
use ui::{SharedString, TableResizeBehavior, prelude::*};

use super::TableView;
use crate::{FitAllColumns, FitColumn, NarrowColumn, WidenColumn, types::AnyColumn};

pub(crate) const MIN_COLUMN_REMS: f32 = 3.;
const MAX_FITTED_REMS: f32 = 40.;
const MIN_INITIAL_REMS: f32 = 5.;
const MAX_INITIAL_REMS: f32 = 25.;
const WIDTH_STEP_REMS: f32 = 4.;
/// The narrowest a column is while one of its cells holds an input.
const EMBEDDED_CELL_REMS: f32 = 10.;
const CELL_PADDING_REMS: f32 = 0.5;
const CELL_SLACK: Pixels = px(6.);
/// Leaves room for the fade that the sort and filter buttons appear over.
const HEADER_ROOM: Pixels = px(28.);
/// Shaping every row of a large result would be slow, and the widest text is among the longest.
const MEASURED_LINES: usize = 16;
const MEASURED_CHARACTERS: usize = 200;

impl TableView {
    /// Makes every column start as wide as its content, within limits, instead of at a fixed width.
    pub fn fit_initial_column_widths(&mut self) {
        self.fits_initial_widths = true;
        self.needs_width_fit = true;
    }

    /// The width of a data column.
    pub fn column_width(&self, column: usize, window: &Window, cx: &App) -> Pixels {
        let widths = self.column_widths.read(cx);
        let rem_size = window.rem_size();
        // The first column of the grid holds the row numbers.
        if column + 2 > widths.cols() {
            return px(0.);
        }
        widths.pinned_width(column + 2, rem_size) - widths.pinned_width(column + 1, rem_size)
    }

    pub(crate) fn set_column_width(
        &mut self,
        column: usize,
        width: Pixels,
        cx: &mut Context<Self>,
    ) {
        self.column_widths.update(cx, |widths, cx| {
            if column + 2 > widths.cols() {
                return;
            }
            widths.set_column_configuration(
                column + 1,
                AbsoluteLength::Pixels(width),
                TableResizeBehavior::MinSize(MIN_COLUMN_REMS),
            );
            cx.notify();
        });
        cx.notify();
    }

    pub fn fit_column(&mut self, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let rem_size = window.rem_size();
        let width = self
            .content_width(column, window, cx)
            .clamp(rem_size * MIN_COLUMN_REMS, rem_size * MAX_FITTED_REMS);
        self.set_column_width(column, width, cx);
    }

    pub fn fit_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for column in 0..self.engine.contents.number_of_cols {
            self.fit_column(column, window, cx);
        }
    }

    pub(crate) fn fit_pending_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let column_count = self.engine.contents.number_of_cols;
        if !self.needs_width_fit || self.is_loading || column_count == 0 {
            return;
        }
        self.needs_width_fit = false;
        let rem_size = window.rem_size();
        for column in 0..column_count {
            let width = self
                .content_width(column, window, cx)
                .clamp(rem_size * MIN_INITIAL_REMS, rem_size * MAX_INITIAL_REMS);
            self.set_column_width(column, width, cx);
        }
    }

    /// The width that shows the header and every loaded row of a column in full.
    fn content_width(&self, column: usize, window: &Window, cx: &App) -> Pixels {
        let theme_settings = theme::theme_settings(cx);
        let font = theme_settings.buffer_font(cx).clone();
        let rem_size = window.rem_size();
        let column = AnyColumn(column);
        let padding = rem_size * CELL_PADDING_REMS + CELL_SLACK;

        let header_width = self
            .engine
            .contents
            .headers
            .get(column)
            .and_then(|header| header.display_value())
            .map_or(px(0.), |name| {
                widest_line(
                    [name.as_ref()].into_iter(),
                    &font,
                    theme_settings.buffer_font_size(cx),
                    window,
                )
            })
            + HEADER_ROOM;
        let cell_texts = self
            .engine
            .contents
            .rows
            .iter()
            .filter_map(|row| Some(row.get(column)?.display_value()?.as_ref()));
        let cell_width = widest_line(cell_texts, &font, rem_size, window);
        header_width.max(cell_width) + padding
    }

    pub(crate) fn widen_column(
        &mut self,
        _: &WidenColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.resize_focused_column(WIDTH_STEP_REMS, window, cx);
    }

    pub(crate) fn narrow_column(
        &mut self,
        _: &NarrowColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.resize_focused_column(-WIDTH_STEP_REMS, window, cx);
    }

    fn resize_focused_column(&mut self, rems: f32, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, column)) = self.focused_cell() else {
            return;
        };
        let rem_size = window.rem_size();
        let width = (self.column_width(column, window, cx) + rem_size * rems)
            .max(rem_size * MIN_COLUMN_REMS);
        self.set_column_width(column, width, cx);
        self.scroll_to_reveal_column(column, window, cx);
    }

    pub(crate) fn fit_focused_column(
        &mut self,
        _: &FitColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, column)) = self.focused_cell() {
            self.fit_column(column, window, cx);
            self.scroll_to_reveal_column(column, window, cx);
        }
    }

    pub(crate) fn fit_every_column(
        &mut self,
        _: &FitAllColumns,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fit_all_columns(window, cx);
    }

    /// Widens a column that is too narrow to type in, until [`Self::restore_widened_column`].
    pub(crate) fn widen_for_embedded_cell(
        &mut self,
        column: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let minimum = window.rem_size() * EMBEDDED_CELL_REMS;
        let width = self.column_width(column, window, cx);
        if width < minimum {
            self.widened_column = Some((column, width));
            self.set_column_width(column, minimum, cx);
        }
    }

    pub(crate) fn restore_widened_column(&mut self, cx: &mut Context<Self>) {
        if let Some((column, width)) = self.widened_column.take() {
            self.set_column_width(column, width, cx);
        }
    }
}

fn widest_line<'a>(
    texts: impl Iterator<Item = &'a str>,
    font: &Font,
    font_size: Pixels,
    window: &Window,
) -> Pixels {
    let mut lines = texts
        .flat_map(str::lines)
        .map(|line| {
            let line = line
                .char_indices()
                .nth(MEASURED_CHARACTERS)
                .map_or(line, |(end, _)| &line[..end]);
            let estimated_width: usize = line
                .chars()
                .map(|character| if character.is_ascii() { 1 } else { 2 })
                .sum();
            (estimated_width, line)
        })
        .collect::<Vec<_>>();
    if lines.len() > MEASURED_LINES {
        lines.select_nth_unstable_by_key(MEASURED_LINES, |(width, _)| std::cmp::Reverse(*width));
        lines.truncate(MEASURED_LINES);
    }
    lines
        .into_iter()
        .map(|(_, line)| {
            let run = TextRun {
                len: line.len(),
                font: font.clone(),
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window
                .text_system()
                .shape_line(
                    SharedString::from(line.to_string()),
                    font_size,
                    &[run],
                    None,
                )
                .width
        })
        .fold(px(0.), Pixels::max)
}
