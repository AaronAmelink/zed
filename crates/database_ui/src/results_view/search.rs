//! Finds values in the grid with the search bar of the pane.

use std::{collections::HashMap, sync::Arc};

use gpui::{App, AppContext as _, Context, EventEmitter, SharedString, Task, Window};
use project::search::SearchQuery;
use search::{BufferSearchBar, SearchOptions};
use settings::SeedQuerySetting;
use vim::SearchSubmit;
use workspace::Workspace;
use workspace::searchable::{
    Direction, SearchEvent, SearchOptions as SupportedOptions, SearchToken, SearchableItem,
};

use super::{ResultsView, vim::Mode};
use crate::SearchForCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellMatch {
    row: usize,
    column: usize,
}

impl EventEmitter<SearchEvent> for ResultsView {}

/// Under vim, enter in the search bar goes to the match and back to the item. Vim only does this
/// for editors, so results handle it themselves.
pub(crate) fn submit_search(
    workspace: &mut Workspace,
    _: &SearchSubmit,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let pane = workspace.active_pane().read(cx);
    let search_bar = pane.toolbar().read(cx).item_of_type::<BufferSearchBar>();
    let results = pane
        .active_item()
        .and_then(|item| item.downcast::<ResultsView>());
    let (Some(search_bar), Some(_)) = (search_bar, results) else {
        cx.propagate();
        return;
    };
    search_bar.update(cx, |search_bar, cx| {
        search_bar.select_match(Direction::Next, 0, window, cx);
        search_bar.focus_editor(&Default::default(), window, cx);
    });
}

/// Whether a search finds a cell. A null is only found by searching for exactly "null".
fn is_found(query: &SearchQuery, value: &Option<SharedString>) -> bool {
    match value {
        Some(text) => !query.search_str(text).is_empty(),
        None if query.case_sensitive() => query.as_str() == "NULL",
        None => query.as_str().eq_ignore_ascii_case("null"),
    }
}

impl ResultsView {
    /// The cells that are shown and have a value, row by row.
    fn searched_cells(&self, cx: &App) -> Vec<(CellMatch, Option<SharedString>)> {
        self.table
            .read(cx)
            .visible_rows()
            .into_iter()
            .flat_map(|row| {
                (0..self.columns.len()).filter_map(move |column| {
                    let value = match self.staged.value(row, column) {
                        Some(value) => value.clone().map(SharedString::from),
                        None => self.rows.get(row)?.get(column)?.clone(),
                    };
                    Some((CellMatch { row, column }, value))
                })
            })
            .collect()
    }

    /// Where a cell comes in the grid, as shown.
    fn cell_order(&self, cx: &App) -> impl Fn(usize, usize) -> (usize, usize) + use<> {
        let positions = self
            .table
            .read(cx)
            .visible_rows()
            .into_iter()
            .enumerate()
            .map(|(position, row)| (row, position))
            .collect::<HashMap<_, _>>();
        move |row, column| (positions.get(&row).copied().unwrap_or(usize::MAX), column)
    }

    /// Goes to the next cell with the value of the focused one and searches for it, so that the
    /// other matches are marked too.
    pub(super) fn search_for_cell(
        &mut self,
        _: &SearchForCell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.take_count();
        let Some((row, column)) = self.table.read(cx).focused_cell() else {
            return;
        };
        let text = match self.current_value(row, column) {
            Some(Some(text)) if !text.is_empty() => text,
            Some(None) => "null".to_string(),
            _ => {
                self.report("The cell has no text to search for", cx);
                return;
            }
        };
        let search_bar = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).pane_for(&cx.entity()))
            .and_then(|pane| {
                pane.read(cx)
                    .toolbar()
                    .read(cx)
                    .item_of_type::<BufferSearchBar>()
            });
        let Some(search_bar) = search_bar else {
            self.report("This pane has no search bar", cx);
            return;
        };

        let order = self.cell_order(cx);
        let cursor = order(row, column);
        let needle = text.to_lowercase();
        let found = self
            .searched_cells(cx)
            .into_iter()
            .filter(|(_, value)| match value {
                Some(value) => value.to_lowercase().contains(&needle),
                None => needle == "null",
            })
            .map(|(found, _)| found)
            .collect::<Vec<_>>();
        let next = found
            .iter()
            .find(|found| order(found.row, found.column) > cursor)
            .or(found.first());
        if let Some(next) = next {
            self.go_to_match(*next, window, cx);
        }
        // The bar asks this view about itself, so this update has to end first.
        window.defer(cx, move |window, cx| {
            search_bar.update(cx, |search_bar, cx| {
                if search_bar.show(window, cx) {
                    drop(search_bar.search(&text, Some(SearchOptions::NONE), true, window, cx));
                }
            });
        });
    }

    fn go_to_match(&mut self, found: CellMatch, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_cell_input(window, cx);
        if self.mode != Mode::Normal {
            self.leave_visual_mode(cx);
        }
        self.table.update(cx, |table, cx| {
            table.select_cell(found.row, found.column, window, cx);
        });
    }
}

impl SearchableItem for ResultsView {
    type Match = CellMatch;

    fn supported_options(&self) -> SupportedOptions {
        SupportedOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn clear_matches(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.table
            .update(cx, |table, cx| table.set_search_matches([], None, cx));
    }

    fn update_matches(
        &mut self,
        matches: &[CellMatch],
        active_match_index: Option<usize>,
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = active_match_index
            .and_then(|index| matches.get(index))
            .map(|found| (found.row, found.column));
        self.table.update(cx, |table, cx| {
            let cells = matches.iter().map(|found| (found.row, found.column));
            table.set_search_matches(cells, active, cx);
        });
    }

    fn query_suggestion(
        &mut self,
        _: Option<SeedQuerySetting>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> String {
        String::new()
    }

    fn activate_match(
        &mut self,
        index: usize,
        matches: &[CellMatch],
        _: SearchToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(&found) = matches.get(index) {
            self.go_to_match(found, window, cx);
            cx.emit(SearchEvent::ActiveMatchChanged);
        }
    }

    fn select_matches(
        &mut self,
        _: &[CellMatch],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &CellMatch,
        _: &SearchQuery,
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<CellMatch>> {
        let cells = self.searched_cells(cx);
        cx.background_spawn(async move {
            cells
                .into_iter()
                .filter(|(_, value)| is_found(&query, value))
                .map(|(found, _)| found)
                .collect()
        })
    }

    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[CellMatch],
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let order = self.cell_order(cx);
        let (row, column) = self.table.read(cx).focused_cell()?;
        let cursor = order(row, column);
        let is_found_from_cursor = |found: &CellMatch| {
            let position = order(found.row, found.column);
            match direction {
                Direction::Next => position >= cursor,
                Direction::Prev => position <= cursor,
            }
        };
        match direction {
            Direction::Next => matches
                .iter()
                .position(is_found_from_cursor)
                .or_else(|| (!matches.is_empty()).then_some(0)),
            Direction::Prev => matches
                .iter()
                .rposition(is_found_from_cursor)
                .or_else(|| matches.len().checked_sub(1)),
        }
    }

    /// Steps from the cursor, which may have moved away from the last match. A count of zero
    /// stays on the current one.
    fn match_index_for_direction(
        &mut self,
        matches: &[CellMatch],
        current_index: usize,
        direction: Direction,
        count: usize,
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let cursor = self.table.read(cx).focused_cell();
        let (Some((row, column)), Some(steps), false) =
            (cursor, count.checked_sub(1), matches.is_empty())
        else {
            return current_index;
        };
        let order = self.cell_order(cx);
        let cursor = order(row, column);
        let length = matches.len();
        match direction {
            Direction::Next => {
                let first = matches
                    .iter()
                    .position(|found| order(found.row, found.column) > cursor)
                    .unwrap_or(0);
                (first + steps % length) % length
            }
            Direction::Prev => {
                let first = matches
                    .iter()
                    .rposition(|found| order(found.row, found.column) < cursor)
                    .unwrap_or(length - 1);
                (first + length - steps % length) % length
            }
        }
    }
}
