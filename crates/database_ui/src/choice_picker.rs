//! A fuzzy-searchable list of things to open, which may still be loading.

use std::{rc::Rc, sync::Arc};

use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

const MAX_MATCHES: usize = 100;

pub struct Choice {
    pub label: SharedString,
    pub detail: Option<SharedString>,
    pub open: Rc<dyn Fn(&mut Window, &mut App)>,
}

pub struct ChoicePicker {
    pub(crate) picker: Entity<Picker<ChoiceListDelegate>>,
    /// Ends with the picker.
    details_task: Option<Task<()>>,
}

impl ChoicePicker {
    /// Starts out loading, until [`Self::show`] is called.
    pub fn new(
        placeholder: &'static str,
        nothing_found: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = ChoiceListDelegate {
            choice_picker: cx.weak_entity(),
            placeholder,
            empty_message: "Loading…".into(),
            nothing_found,
            choices: Vec::new(),
            candidates: Arc::default(),
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        Self {
            picker,
            details_task: None,
        }
    }

    /// Keeps the task that fills in details while the picker is open.
    pub fn load_details(&mut self, task: Task<()>) {
        self.details_task = Some(task);
    }

    pub fn set_detail(&mut self, index: usize, detail: SharedString, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            if let Some(choice) = picker.delegate.choices.get_mut(index) {
                choice.detail = Some(detail);
                cx.notify();
            }
        });
    }

    /// Lists `choices`, or says why there are none.
    pub fn show(
        &mut self,
        choices: Result<Vec<Choice>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            let delegate = &mut picker.delegate;
            let (choices, empty_message) = match choices {
                Ok(choices) if choices.is_empty() => (choices, delegate.nothing_found.into()),
                Ok(choices) => (choices, "No matches".into()),
                Err(error) => (Vec::new(), error.into()),
            };
            delegate.candidates = Arc::new(
                choices
                    .iter()
                    .enumerate()
                    .map(|(index, choice)| StringMatchCandidate::new(index, &choice.label))
                    .collect(),
            );
            delegate.choices = choices;
            delegate.empty_message = empty_message;
            picker.refresh(window, cx);
        });
    }
}

impl EventEmitter<DismissEvent> for ChoicePicker {}

impl Focusable for ChoicePicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl ModalView for ChoicePicker {}

impl Render for ChoicePicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseChoicePicker")
            .w(rems(40.))
            .child(self.picker.clone())
    }
}

pub struct ChoiceListDelegate {
    choice_picker: WeakEntity<ChoicePicker>,
    placeholder: &'static str,
    /// What the list says while it has no matches.
    pub(crate) empty_message: SharedString,
    nothing_found: &'static str,
    choices: Vec<Choice>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl ChoiceListDelegate {
    #[cfg(test)]
    pub(crate) fn details(&self) -> Vec<String> {
        self.choices
            .iter()
            .filter_map(|choice| choice.detail.as_ref().map(ToString::to_string))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn matched_labels(&self) -> Vec<String> {
        self.matches
            .iter()
            .map(|found| found.string.clone())
            .collect()
    }
}

impl PickerDelegate for ChoiceListDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "DatabaseChoice"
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
        self.placeholder.into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(self.empty_message.clone())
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
        let Some(open) = self
            .matches
            .get(self.selected_index)
            .and_then(|found| self.choices.get(found.candidate_id))
            .map(|choice| choice.open.clone())
        else {
            return;
        };
        self.dismissed(window, cx);
        // The modal hands focus back as it closes, so open after that.
        window.defer(cx, move |window, cx| open(window, cx));
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.choice_picker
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
        let choice = self.choices.get(found.candidate_id)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(HighlightedLabel::new(
                    found.string.clone(),
                    found.positions.clone(),
                ))
                .when_some(choice.detail.clone(), |item, detail| {
                    item.end_slot(
                        Label::new(detail)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                }),
        )
    }
}
