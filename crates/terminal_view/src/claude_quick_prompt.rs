use crate::{
    TerminalView,
    claude_code::{
        Detection, detect_claude_code_terminal, format_reference, reveal_terminal,
        type_into_terminal, without_control_characters,
    },
    claude_launch::start_claude_code,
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
use util::ResultExt as _;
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
    let detection = detect_claude_code_terminal(workspace, cx).map(|(_, detection)| detection);
    let weak_workspace = cx.weak_entity();
    workspace.toggle_modal(window, cx, move |window, cx| {
        ClaudeQuickPrompt::new(weak_workspace, reference, detection, window, cx)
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

const STARTS_CLAUDE_CODE_HINT: &str = "Enter starts Claude Code with this prompt";
const PUTS_INTO_TERMINAL_HINT: &str = "Enter puts this prompt into the Claude Code terminal";

pub struct ClaudeQuickPrompt {
    editor: Entity<Editor>,
    reference: Option<String>,
    workspace: WeakEntity<Workspace>,
    message: Option<(SharedString, Color)>,
    starting: bool,
}

impl ClaudeQuickPrompt {
    fn new(
        workspace: WeakEntity<Workspace>,
        reference: Option<String>,
        detection: Option<Detection>,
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
            message: match detection {
                None => Some(STARTS_CLAUDE_CODE_HINT),
                Some(Detection::TitleGlyph) => Some(PUTS_INTO_TERMINAL_HINT),
                Some(Detection::ForegroundProcess | Detection::Task) => None,
            }
            .map(|hint| (hint.into(), Color::Muted)),
            starting: false,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.editor.read(cx).text(cx);
        let Some(text) = quick_prompt_text(&prompt, self.reference.as_deref()) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            return;
        };
        if self.starting {
            return;
        }
        let Some((view, detection)) = detect_claude_code_terminal(workspace.read(cx), cx) else {
            self.start_with_prompt(text, window, cx);
            return;
        };
        let delivered = match detection {
            Detection::TitleGlyph => {
                type_into_terminal(&view, &without_control_characters(&text), cx)
            }
            Detection::ForegroundProcess | Detection::Task => send_prompt(&view, &text, cx),
        };
        if delivered {
            cx.emit(DismissEvent);
            if detection == Detection::TitleGlyph {
                // Deferred so that closing the box doesn't take the focus back.
                window.defer(cx, move |window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        reveal_terminal(workspace, &view, window, cx)
                    })
                });
            }
        } else {
            self.message = Some((
                "The Claude Code terminal is read-only".into(),
                Color::Warning,
            ));
            cx.notify();
        }
    }

    fn start_with_prompt(&mut self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        self.starting = true;
        let workspace = self.workspace.clone();
        let start = start_claude_code(workspace.clone(), Some(prompt), window, cx);
        cx.spawn_in(window, async move |this, cx| match start.await {
            Ok(view) => {
                // The new terminal doesn't take focus while this box is open. If
                // the box was closed in the meantime, focus stays where it is.
                if this.update(cx, |_, cx| cx.emit(DismissEvent)).is_ok() {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            reveal_terminal(workspace, &view, window, cx)
                        })
                        .log_err();
                }
            }
            Err(error) => {
                let message = format!("Could not start Claude Code: {error:#}");
                let shown_in_box = this.update(cx, |this, cx| {
                    this.starting = false;
                    this.message = Some((message.clone().into(), Color::Warning));
                    cx.notify();
                });
                if shown_in_box.is_err() {
                    workspace
                        .update(cx, |workspace, cx| workspace.show_error(message, cx))
                        .log_err();
                }
            }
        })
        .detach();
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
            .when_some(self.message.clone(), |this, (message, color)| {
                this.child(
                    div()
                        .px_2()
                        .pb_1()
                        .child(Label::new(message).size(LabelSize::Small).color(color)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        claude_code::find_claude_code_terminal,
        claude_launch::tests::{init_claude_workspace, resolve_spawn, set_global_tasks},
        tests::{add_display_only_terminal, init_test_with_window},
    };
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::time::Duration;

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

    fn open_box(
        workspace: &Entity<Workspace>,
        prompt: &str,
        cx: &mut VisualTestContext,
    ) -> Entity<ClaudeQuickPrompt> {
        cx.update(|window, cx| workspace.update(cx, |workspace, cx| toggle(workspace, window, cx)));
        let modal = cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_modal::<ClaudeQuickPrompt>(cx)
                .unwrap()
        });
        cx.update(|window, cx| {
            let editor = modal.read(cx).editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(prompt, window, cx));
        });
        modal
    }

    fn confirm(modal: &Entity<ClaudeQuickPrompt>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            modal.update(cx, |modal, cx| modal.confirm(&menu::Confirm, window, cx))
        });
    }

    fn terminals(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<Entity<TerminalView>> {
        cx.update(|_, cx| {
            workspace
                .read(cx)
                .items_of_type::<TerminalView>(cx)
                .collect()
        })
    }

    fn box_is_open(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        cx.update(|_, cx| {
            workspace
                .read(cx)
                .active_modal::<ClaudeQuickPrompt>(cx)
                .is_some()
        })
    }

    fn message(modal: &Entity<ClaudeQuickPrompt>, cx: &mut VisualTestContext) -> String {
        modal.read_with(cx, |modal, _| {
            modal
                .message
                .as_ref()
                .map(|(message, _)| message.to_string())
                .unwrap_or_default()
        })
    }

    #[gpui::test]
    async fn test_enter_starts_claude_code_with_the_prompt(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, true).await;
        // `echo` stands in for Claude Code, which tests must never start.
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "echo", "args": ["--flag"] }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("echo"));
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let modal = open_box(&workspace, "fix it", &mut cx);
        assert_eq!(message(&modal, &mut cx), STARTS_CLAUDE_CODE_HINT);
        confirm(&modal, &mut cx);
        confirm(&modal, &mut cx);
        drop(modal);
        for _ in 0..1000 {
            cx.run_until_parked();
            if !box_is_open(&workspace, &mut cx) {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        cx.run_until_parked();

        assert!(!box_is_open(&workspace, &mut cx));
        let views = terminals(&workspace, &mut cx);
        assert_eq!(views.len(), 1);
        cx.update(|window, cx| {
            assert!(views[0].focus_handle(cx).is_focused(window));
            let terminal = views[0].read(cx).terminal.read(cx);
            let task = &terminal.task().unwrap().spawned_task;
            let command_line = task.args.last().unwrap();
            assert!(
                command_line.ends_with("echo --flag -- 'fix it'"),
                "{command_line}"
            );
            let inventory = project
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .unwrap();
            assert!(inventory.read(cx).last_scheduled_task(None).is_none());
        });
    }

    #[gpui::test]
    async fn test_failure_to_start_keeps_the_prompt(cx: &mut TestAppContext) {
        let (_project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let modal = open_box(&workspace, "   ", &mut cx);
        confirm(&modal, &mut cx);
        cx.run_until_parked();
        assert_eq!(message(&modal, &mut cx), STARTS_CLAUDE_CODE_HINT);

        cx.update(|window, cx| {
            let editor = modal.read(cx).editor.clone();
            editor.update(cx, |editor, cx| editor.set_text("fix it", window, cx));
        });
        confirm(&modal, &mut cx);
        cx.run_until_parked();

        assert_eq!(
            message(&modal, &mut cx),
            "Could not start Claude Code: the terminal panel is not available"
        );
        assert!(box_is_open(&workspace, &mut cx));
        assert!(terminals(&workspace, &mut cx).is_empty());
        modal.read_with(&mut cx, |modal, cx| {
            assert_eq!(modal.editor.read(cx).text(cx), "fix it");
            assert!(!modal.starting);
        });
    }

    #[gpui::test]
    async fn test_title_only_match_is_typed_into_but_not_submitted(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        let (_pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, _| {
            terminal.breadcrumb_text = "\u{2733} Fix the tests".into();
        });

        let modal = open_box(&workspace, "fix\nthe\r\ntests\u{1b}\u{3}\t now", &mut cx);
        assert_eq!(message(&modal, &mut cx), PUTS_INTO_TERMINAL_HINT);
        confirm(&modal, &mut cx);
        drop(modal);
        cx.run_until_parked();

        assert!(!box_is_open(&workspace, &mut cx));
        let input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input, vec![b"fix the tests now".to_vec()]);
        cx.update(|window, cx| assert!(view.focus_handle(cx).is_focused(window)));
    }

    #[gpui::test]
    async fn test_task_match_is_submitted_without_moving_focus(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, true).await;
        // `cat` waits for input, so the task keeps running.
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "cat" }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("cat"));
        let view = window_handle
            .update(cx, |_, window, cx| {
                start_claude_code(workspace.downgrade(), None, window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        let terminal = view.read_with(cx, |view, _| view.terminal.clone());
        add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let focused_before = cx.update(|window, cx| window.focused(cx));

        let modal = open_box(&workspace, "fix it", &mut cx);
        assert_eq!(message(&modal, &mut cx), "");
        confirm(&modal, &mut cx);
        drop(modal);
        cx.run_until_parked();

        assert!(!box_is_open(&workspace, &mut cx));
        let input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input, vec![b"fix it".to_vec(), b"\r".to_vec()]);
        cx.update(|window, cx| assert!(window.focused(cx) == focused_before));
    }

    #[gpui::test]
    async fn test_ended_claude_code_task_is_not_reused(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, true).await;
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "echo" }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("echo"));
        let view = window_handle
            .update(cx, |_, window, cx| {
                start_claude_code(workspace.downgrade(), None, window, cx)
            })
            .unwrap()
            .await
            .unwrap();
        let terminal = view.read_with(cx, |view, _| view.terminal.clone());
        terminal
            .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))
            .await;
        cx.run_until_parked();
        terminal.update(cx, |terminal, _| {
            terminal.breadcrumb_text = "\u{2733} Fix the tests".into();
        });

        cx.read(|cx| {
            assert_eq!(find_claude_code_terminal(workspace.read(cx), cx), None);
        });
    }
}
