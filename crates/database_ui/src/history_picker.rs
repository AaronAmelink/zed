//! A fuzzy-searchable list of the statements that were run on a connection.

use std::sync::Arc;

use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

use crate::{
    query_history::{HistoryEntry, unix_seconds},
    query_view::QueryView,
};

const MAX_PREVIEW_CHARACTERS: usize = 100;
const MAX_MATCHES: usize = 100;

pub struct HistoryPicker {
    pub(crate) picker: Entity<Picker<HistoryDelegate>>,
}

impl HistoryPicker {
    pub fn new(
        entries: Vec<HistoryEntry>,
        query_view: WeakEntity<QueryView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let candidates = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| StringMatchCandidate::new(index, &single_line(&entry.statement)))
            .collect();
        let delegate = HistoryDelegate {
            history_picker: cx.weak_entity(),
            query_view,
            entries,
            candidates: Arc::new(candidates),
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl EventEmitter<DismissEvent> for HistoryPicker {}

impl Focusable for HistoryPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl ModalView for HistoryPicker {}

impl Render for HistoryPicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseQueryHistory")
            .w(rems(40.))
            .child(self.picker.clone())
    }
}

/// Collapses line breaks, so that every statement fits on one row.
fn single_line(statement: &str) -> String {
    let line = statement.split_whitespace().collect::<Vec<_>>().join(" ");
    util::truncate_and_trailoff(&line, MAX_PREVIEW_CHARACTERS)
}

pub(crate) fn age(executed_at: i64, now: i64) -> String {
    let seconds = now.saturating_sub(executed_at).max(0);
    match seconds {
        0..60 => "just now".to_string(),
        60..3_600 => format!("{}m ago", seconds / 60),
        3_600..86_400 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

pub struct HistoryDelegate {
    history_picker: WeakEntity<HistoryPicker>,
    query_view: WeakEntity<QueryView>,
    /// Newest first.
    entries: Vec<HistoryEntry>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    pub(crate) matches: Vec<StringMatch>,
    selected_index: usize,
}

impl PickerDelegate for HistoryDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "DatabaseQueryHistory"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search query history…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = if query.is_empty() {
                candidates
                    .iter()
                    .map(|candidate| StringMatch {
                        candidate_id: candidate.id,
                        score: 0.,
                        positions: Vec::new(),
                        string: candidate.string.clone(),
                    })
                    .collect()
            } else {
                match_strings(
                    candidates,
                    &query,
                    false,
                    true,
                    MAX_MATCHES,
                    Arc::default(),
                    executor,
                )
                .await
            };
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let statement = self
            .matches
            .get(self.selected_index)
            .and_then(|found| self.entries.get(found.candidate_id))
            .map(|entry| entry.statement.clone());
        self.dismissed(window, cx);
        if let Some(statement) = statement {
            let query_view = self.query_view.clone();
            // The modal hands focus back as it closes, so insert after that.
            window.defer(cx, move |window, cx| {
                query_view
                    .update(cx, |view, cx| view.insert_statement(&statement, window, cx))
                    .log_err();
            });
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.history_picker
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let found = self.matches.get(index)?;
        let entry = self.entries.get(found.candidate_id)?;
        let details = format!(
            "{} · {} ms · {}",
            util::truncate_and_trailoff(&single_line(&entry.outcome), 24),
            entry.duration_milliseconds,
            age(entry.executed_at, unix_seconds())
        );
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(HighlightedLabel::new(
                    found.string.clone(),
                    found.positions.clone(),
                ))
                .end_slot(
                    Label::new(details)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
    }
}
