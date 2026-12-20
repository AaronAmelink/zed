use crate::{
    TerminalView,
    claude_code::{find_claude_code_terminal, format_reference},
    floating_terminal::floating_overlay_size,
};
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, SharedString,
    WeakEntity, Window,
};
use language::Point;
use project::ProjectItem as _;
use ui::prelude::*;
use workspace::{ModalView, Workspace};
use zed_actions::claude_code::QuickPrompt;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &QuickPrompt, window, cx| {
            toggle(workspace, window, cx);
        });
    })
    .detach();
}

fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if workspace.active_modal::<ClaudeQuickPrompt>(cx).is_some() {
        workspace.hide_modal(window, cx);
        return;
    }
    let reference = active_editor_reference(workspace, cx);
    let has_terminal = find_claude_code_terminal(workspace, cx).is_some();
    let weak_workspace = cx.weak_entity();
    workspace.toggle_modal(window, cx, move |window, cx| {
        ClaudeQuickPrompt::new(weak_workspace, reference, has_terminal, window, cx)
    });
}

/// The reference to attach to a prompt: the active editor's selection, or its
/// whole file when nothing is selected.
fn active_editor_reference(workspace: &Workspace, cx: &mut App) -> Option<String> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    editor.update(cx, |editor, cx| {
        let display_snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest::<Point>(&display_snapshot);
        let (buffer, buffer_start) = editor
            .buffer()
            .read(cx)
            .point_to_buffer_point(selection.start, cx)?;
        let project_path = buffer.read(cx).project_path(cx)?;
        let path = project_path.path.as_unix_str().to_string();
        if selection.is_empty() {
            return Some(format_reference(&path, None, None));
        }
        let mut end_row = selection.end.row;
        if selection.end.column == 0 && end_row > selection.start.row {
            end_row -= 1;
        }
        let start_line = buffer_start.row + 1;
        Some(format_reference(
            &path,
            Some(start_line),
            Some(start_line + (end_row - selection.start.row)),
        ))
    })
}

/// The text typed into Claude Code: the prompt followed by the reference.
pub(crate) fn quick_prompt_text(prompt: &str, reference: Option<&str>) -> Option<String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return None;
    }
    match reference.map(str::trim).filter(|reference| !reference.is_empty()) {
        Some(reference) => Some(format!("{prompt} {reference}")),
        None => Some(prompt.to_string()),
    }
}

/// Pastes the prompt into the terminal and presses Enter, without moving focus.
pub(crate) fn send_prompt(view: &Entity<TerminalView>, text: &str, cx: &mut App) -> bool {
    view.update(cx, |view, cx| {
        if view.read_only {
            return false;
        }
        view.terminal.update(cx, |terminal, _| {
            terminal.paste(text);
            terminal.input(b"\r".to_vec());
        });
        true
    })
}

const NO_TERMINAL_MESSAGE: &str = "No Claude Code terminal is running in this workspace";

pub struct ClaudeQuickPrompt {
    editor: Entity<Editor>,
    reference: Option<String>,
    workspace: WeakEntity<Workspace>,
    message: Option<SharedString>,
}

impl ClaudeQuickPrompt {
    fn new(
        workspace: WeakEntity<Workspace>,
        reference: Option<String>,
        has_terminal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Ask Claude Code", window, cx);
            editor
        });
        Self {
            editor,
            reference,
            workspace,
            message: (!has_terminal).then(|| NO_TERMINAL_MESSAGE.into()),
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.editor.read(cx).text(cx);
        let Some(text) = quick_prompt_text(&prompt, self.reference.as_deref()) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            return;
        };
        let Some(view) = find_claude_code_terminal(workspace.read(cx), cx) else {
            self.message = Some(NO_TERMINAL_MESSAGE.into());
            cx.notify();
            return;
        };
        if send_prompt(&view, &text, cx) {
            cx.emit(DismissEvent);
        } else {
            self.message = Some("The Claude Code terminal is read-only".into());
            cx.notify();
        }
    }
}

impl EventEmitter<DismissEvent> for ClaudeQuickPrompt {}

impl Focusable for ClaudeQuickPrompt {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ModalView for ClaudeQuickPrompt {}

impl Render for ClaudeQuickPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = floating_overlay_size(window).width * 0.5;
        v_flex()
            .key_context("ClaudeQuickPrompt")
            .elevation_3(cx)
            .w(width)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .child(div().px_2().py_1().child(self.editor.clone()))
            .when_some(self.reference.clone(), |this, reference| {
                this.child(
                    div().px_2().pb_1().child(
                        Label::new(format!("Attaching {}", reference.trim()))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .when_some(self.message.clone(), |this, message| {
                this.child(
                    div().px_2().pb_1().child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{add_display_only_terminal, init_test_with_window};
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn test_quick_prompt_text() {
        assert_eq!(
            quick_prompt_text("  fix this  ", Some("@src/lib.rs (lines 2-4) ")),
            Some("fix this @src/lib.rs (lines 2-4)".to_string())
        );
        assert_eq!(
            quick_prompt_text("explain", Some("@src/lib.rs ")),
            Some("explain @src/lib.rs".to_string())
        );
        assert_eq!(
            quick_prompt_text("just a question", None),
            Some("just a question".to_string())
        );
        assert_eq!(quick_prompt_text("   ", Some("@a.rs ")), None);
    }

    #[gpui::test]
    async fn test_send_prompt_pastes_text_then_presses_enter(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let text = quick_prompt_text("fix this", Some("@src/lib.rs (lines 2-4) "))
            .expect("prompt is not empty");
        assert!(cx.update(|_, cx| send_prompt(&view, &text, cx)));
        let input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(
            input,
            vec![b"fix this @src/lib.rs (lines 2-4)".to_vec(), b"\r".to_vec()]
        );
    }
}
