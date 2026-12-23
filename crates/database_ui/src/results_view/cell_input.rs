//! The input that replaces a cell of the grid while it is edited: a line of text, or a list of
//! the values that the column accepts.

use std::sync::Arc;

use editor::Editor;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyContext, Render, SharedString,
    Subscription, Task, WeakEntity, Window, anchored, deferred,
};
use multi_buffer::MultiBufferOffset;
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;

use crate::{SaveNull, staged_changes::Value};

const NULL_LABEL: &str = "NULL";

/// Where to edit next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Movement {
    Next,
    Previous,
}

pub enum CellInputEvent {
    Finished {
        /// `None` leaves the cell as it was.
        value: Option<Value>,
        movement: Option<Movement>,
    },
}

/// How a line of text starts out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caret {
    SelectAll,
    Start,
    End,
}

enum InputKind {
    Text {
        editor: Entity<Editor>,
        initial_edit_count: usize,
    },
    Choice {
        text: SharedString,
        picker: Entity<Picker<ChoiceDelegate>>,
    },
}

pub struct CellInput {
    kind: InputKind,
    _blur_subscription: Option<Subscription>,
}

impl CellInput {
    pub fn text(
        text: String,
        placeholder: &str,
        caret: Caret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_use_modal_editing(false);
            editor.set_placeholder_text(placeholder, window, cx);
            let end = MultiBufferOffset(text.len());
            editor.set_text(text, window, cx);
            let start = MultiBufferOffset(0);
            let selection = match caret {
                Caret::SelectAll => start..end,
                Caret::Start => start..start,
                Caret::End => end..end,
            };
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([selection]);
            });
            editor
        });
        let blur_subscription = cx.on_blur(&editor.focus_handle(cx), window, |this, _, cx| {
            this.finish(this.edited_value(cx), None, cx);
        });
        Self {
            kind: InputKind::Text {
                initial_edit_count: edit_count(&editor, cx),
                editor,
            },
            _blur_subscription: Some(blur_subscription),
        }
    }

    /// A list of `choices`, with `NULL` added if `is_nullable`. `current` is preselected.
    pub fn choice(
        choices: Vec<String>,
        is_nullable: bool,
        current: Option<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = match &current {
            Some(Some(text)) => SharedString::from(text.clone()),
            Some(None) => NULL_LABEL.into(),
            None => SharedString::default(),
        };
        let choices = choices
            .into_iter()
            .map(Some)
            .chain(is_nullable.then_some(None))
            .collect::<Vec<_>>();
        let delegate = ChoiceDelegate {
            input: cx.weak_entity(),
            current: current
                .and_then(|current| choices.iter().position(|choice| *choice == current)),
            matches: Vec::new(),
            choices,
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .popover()
                .initial_width(rems(14.))
        });
        Self {
            kind: InputKind::Choice { text, picker },
            _blur_subscription: None,
        }
    }

    /// The typed value, or `None` if nothing was typed.
    pub fn edited_value(&self, cx: &App) -> Option<Value> {
        match &self.kind {
            InputKind::Text {
                editor,
                initial_edit_count,
            } => (edit_count(editor, cx) != *initial_edit_count)
                .then(|| Some(editor.read(cx).text(cx))),
            InputKind::Choice { .. } => None,
        }
    }

    fn finish(&mut self, value: Option<Value>, movement: Option<Movement>, cx: &mut Context<Self>) {
        cx.emit(CellInputEvent::Finished { value, movement });
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.finish(self.edited_value(cx), None, cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.finish(None, None, cx);
    }

    fn edit_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.finish(self.edited_value(cx), Some(Movement::Next), cx);
    }

    fn edit_previous(&mut self, _: &menu::SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.finish(self.edited_value(cx), Some(Movement::Previous), cx);
    }

    fn save_null(&mut self, _: &SaveNull, _: &mut Window, cx: &mut Context<Self>) {
        self.finish(Some(None), None, cx);
    }
}

fn edit_count(editor: &Entity<Editor>, cx: &App) -> usize {
    editor.read(cx).buffer().read(cx).snapshot(cx).edit_count()
}

impl EventEmitter<CellInputEvent> for CellInput {}

impl Focusable for CellInput {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.kind {
            InputKind::Text { editor, .. } => editor.focus_handle(cx),
            InputKind::Choice { picker, .. } => picker.focus_handle(cx),
        }
    }
}

impl Render for CellInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::default();
        key_context.add("DatabaseCellInput");
        let input = div().relative().size_full().font_buffer(cx);
        match &self.kind {
            InputKind::Text { editor, .. } => input
                .key_context(key_context)
                .on_action(cx.listener(Self::confirm))
                .on_action(cx.listener(Self::cancel))
                .on_action(cx.listener(Self::edit_next))
                .on_action(cx.listener(Self::edit_previous))
                .on_action(cx.listener(Self::save_null))
                .child(editor.clone()),
            InputKind::Choice { text, picker } => {
                key_context.add("choice");
                input.key_context(key_context).child(text.clone()).child(
                    div().absolute().left_0().bottom_0().child(
                        deferred(
                            anchored()
                                .snap_to_window_with_margin(px(8.))
                                .child(div().occlude().child(picker.clone())),
                        )
                        .with_priority(1),
                    ),
                )
            }
        }
    }
}

pub struct ChoiceDelegate {
    input: WeakEntity<CellInput>,
    /// `None` is the database's null.
    choices: Vec<Value>,
    current: Option<usize>,
    /// Indices into `choices`.
    matches: Vec<usize>,
    selected_index: usize,
}

fn choice_label(choice: &Value) -> SharedString {
    choice
        .as_ref()
        .map_or_else(|| NULL_LABEL.into(), |text| text.clone().into())
}

impl ChoiceDelegate {
    fn finish(&self, value: Option<Value>, cx: &mut Context<Picker<Self>>) {
        self.input
            .update(cx, |input, cx| input.finish(value, None, cx))
            .log_err();
    }
}

impl PickerDelegate for ChoiceDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "DatabaseCellChoice"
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
        "Filter values…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| choice_label(choice).to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
        self.selected_index = self
            .current
            .filter(|_| query.is_empty())
            .and_then(|current| self.matches.iter().position(|&index| index == current))
            .unwrap_or(0);
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        let chosen = self
            .matches
            .get(self.selected_index)
            .and_then(|&index| self.choices.get(index));
        if let Some(chosen) = chosen.cloned() {
            self.finish(Some(chosen), cx);
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.finish(None, cx);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let choice = self.choices.get(*self.matches.get(index)?)?;
        let color = if choice.is_some() {
            Color::Default
        } else {
            Color::Muted
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(choice_label(choice)).color(color)),
        )
    }
}
