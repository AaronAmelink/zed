//! Shows the whole value of one cell.

use std::sync::Arc;

use editor::Editor;
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Render, SharedString, Window,
};
use language::{Language, language_settings::SoftWrap};
use serde::de::IgnoredAny;
use ui::prelude::*;
use workspace::ModalView;

const MAX_VISIBLE_LINES: usize = 24;

pub struct ValueViewer {
    pub(crate) editor: Entity<Editor>,
    pub(crate) title: SharedString,
}

impl ValueViewer {
    /// `language` highlights the text, which is read-only.
    pub fn new(
        title: SharedString,
        text: String,
        language: Option<Arc<Language>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(1, MAX_VISIBLE_LINES, window, cx);
            editor.set_use_modal_editing(true);
            editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
            editor.set_text(text, window, cx);
            if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                buffer.update(cx, |buffer, cx| buffer.set_language(language, cx));
            }
            editor.set_read_only(true);
            editor
        });
        Self { editor, title }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

/// Puts every entry of a JSON object or array on a line of its own, without changing how any
/// value is written. `None` if `text` is neither.
pub fn indented_json(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with(['{', '[']) || serde_json::from_str::<IgnoredAny>(text).is_err() {
        return None;
    }
    let mut indented = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut is_in_string = false;
    let mut is_escaped = false;
    let new_line = |indented: &mut String, depth: usize| {
        indented.push('\n');
        indented.extend(std::iter::repeat_n("  ", depth));
    };
    for character in text.chars() {
        if is_in_string {
            indented.push(character);
            is_in_string = is_escaped || character != '"';
            is_escaped = !is_escaped && character == '\\';
            continue;
        }
        match character {
            '{' | '[' => {
                indented.push(character);
                depth += 1;
                new_line(&mut indented, depth);
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                let kept = indented.trim_end().len();
                if indented[..kept].ends_with(['{', '[']) {
                    indented.truncate(kept);
                } else {
                    new_line(&mut indented, depth);
                }
                indented.push(character);
            }
            ',' => {
                indented.push(character);
                new_line(&mut indented, depth);
            }
            ':' => indented.push_str(": "),
            '"' => {
                indented.push(character);
                is_in_string = true;
            }
            character if character.is_whitespace() => {}
            character => indented.push(character),
        }
    }
    Some(indented)
}

impl EventEmitter<DismissEvent> for ValueViewer {}

impl Focusable for ValueViewer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ModalView for ValueViewer {}

impl Render for ValueViewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseValueViewer")
            .elevation_3(cx)
            .w(rems(48.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::cancel))
            .child(Label::new(self.title.clone()))
            .child(self.editor.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_indented_json() {
        assert_eq!(
            indented_json(r#" {"a":1.10,"b":[{},[ ],"x,\"}:"],"c":12345678901234567890123} "#)
                .unwrap(),
            "{\n  \"a\": 1.10,\n  \"b\": [\n    {},\n    [],\n    \"x,\\\"}:\"\n  ],\n  \
             \"c\": 12345678901234567890123\n}"
        );
        for text in ["12", "\"text\"", "{not json", "[1] [2]", ""] {
            assert_eq!(indented_json(text), None, "{text}");
        }
    }
}
