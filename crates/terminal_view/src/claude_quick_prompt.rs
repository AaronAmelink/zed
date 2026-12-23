use crate::{
    TerminalView,
    claude_code::{
        ClaudeCodeMonitor, Detection, detect_claude_code_terminal, format_reference,
        type_into_terminal, without_control_characters,
    },
    claude_jump::show_terminal,
    claude_launch::start_claude_code,
    claude_session_store::{ClaudeSessionStore, PollOutcome, PollTarget},
    claude_sessions::{Liveness, liveness},
    floating_terminal::floating_overlay_size,
};
use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Render,
    SharedString, Task, WeakEntity, Window,
};
use language::Point;
use project::ProjectItem as _;
use std::time::Duration;
use task::RevealStrategy;
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};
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
    match reference
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
    {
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

const STARTS_CLAUDE_CODE_HINT: &str = "Enter starts Claude Code in the background";
const SENDING: &str = "Sending…";
const STARTED_IN_BACKGROUND: &str = "Claude Code started in the background";
const WAITING_IN_TAB: &str = "Prompt is waiting in the Claude Code tab, press Enter there";
/// How long the box waits to hear whether a Claude Code session is alive.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(3);

/// The prompt never moves the focus or changes which tab is shown.
pub struct ClaudeQuickPrompt {
    editor: Entity<Editor>,
    reference: Option<String>,
    workspace: WeakEntity<Workspace>,
    message: Option<(SharedString, Color)>,
    /// A prompt is on its way, so another Enter must not send it again.
    busy: bool,
    liveness_check: Task<()>,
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
            message: detection
                .is_none()
                .then(|| (STARTS_CLAUDE_CODE_HINT.into(), Color::Muted)),
            busy: false,
            liveness_check: Task::ready(()),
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
        if self.busy {
            return;
        }
        match detect_claude_code_terminal(workspace.read(cx), cx) {
            None => self.start_in_background(text, window, cx),
            Some((view, Detection::TitleGlyph)) => self.send_if_alive(view, text, window, cx),
            Some((view, Detection::ForegroundProcess | Detection::Task)) => {
                self.submit(&view, &text, cx)
            }
        }
    }

    fn submit(&mut self, view: &Entity<TerminalView>, text: &str, cx: &mut Context<Self>) {
        if send_prompt(view, text, cx) {
            cx.emit(DismissEvent);
        } else {
            self.show_read_only(cx);
        }
    }

    fn show_read_only(&mut self, cx: &mut Context<Self>) {
        self.busy = false;
        self.message = Some((
            "The Claude Code terminal is read-only".into(),
            Color::Warning,
        ));
        cx.notify();
    }

    /// A title stays after Claude Code has exited, and a shell would run what
    /// is submitted to it. So `claude` has to confirm the session first.
    fn send_if_alive(
        &mut self,
        view: Entity<TerminalView>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminals = ClaudeCodeMonitor::try_global(cx)
            .map(|monitor| monitor.read(cx).terminals(cx))
            .unwrap_or_default();
        let terminal = terminals
            .iter()
            .find(|terminal| terminal.id == view.entity_id())
            .cloned();
        let target = view
            .read(cx)
            .project
            .upgrade()
            .and_then(|project| PollTarget::of_project(project.read(cx), cx));
        let (Some(terminal), Some(target), Some(store)) =
            (terminal, target, ClaudeSessionStore::try_global(cx))
        else {
            self.leave_in_terminal(&view, &text, cx);
            return;
        };
        let namesakes = terminals
            .iter()
            .filter(|other| other.host == terminal.host && other.name == terminal.name)
            .count();
        let list_sessions = store.read(cx).list_sessions.clone();
        let listing = list_sessions(target, LIVENESS_TIMEOUT, cx);
        self.busy = true;
        self.message = Some((SENDING.into(), Color::Muted));
        cx.notify();
        self.liveness_check = cx.spawn_in(window, async move |this, cx| {
            let liveness = match (listing.await, &terminal.name) {
                (PollOutcome::Listed(sessions), Some(name)) => {
                    let directories = terminal
                        .cwd
                        .iter()
                        .chain(&terminal.roots)
                        .cloned()
                        .collect::<Vec<_>>();
                    liveness(&sessions, name, &directories, namesakes)
                }
                _ => Liveness::Unknown,
            };
            this.update_in(cx, |this, window, cx| match liveness {
                Liveness::Alive => this.submit(&view, &text, cx),
                Liveness::Exited => this.start_in_background(text, window, cx),
                Liveness::Unknown => this.leave_in_terminal(&view, &text, cx),
            })
            .log_err();
        });
    }

    fn leave_in_terminal(
        &mut self,
        view: &Entity<TerminalView>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if !type_into_terminal(view, &without_control_characters(text), cx) {
            self.show_read_only(cx);
            return;
        }
        cx.emit(DismissEvent);
        show_toast_with_terminal(&self.workspace, WAITING_IN_TAB, view.entity_id(), false, cx);
    }

    fn start_in_background(&mut self, prompt: String, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        let workspace = self.workspace.clone();
        let start = start_claude_code(
            workspace.clone(),
            Some(prompt),
            RevealStrategy::Never,
            window,
            cx,
        );
        cx.spawn(async move |this, cx| match start.await {
            Ok(view) => {
                // The box may be gone by now, which changes nothing.
                this.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                cx.update(|cx| {
                    let terminal = view.entity_id();
                    show_toast_with_terminal(&workspace, STARTED_IN_BACKGROUND, terminal, true, cx);
                });
            }
            Err(error) => {
                let message = format!("Could not start Claude Code: {error:#}");
                let shown_in_box = this.update(cx, |this, cx| {
                    this.busy = false;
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

/// A toast whose "Show" button reveals the terminal.
fn show_toast_with_terminal(
    workspace: &WeakEntity<Workspace>,
    message: &'static str,
    terminal: EntityId,
    autohide: bool,
    cx: &mut App,
) {
    struct ClaudeQuickPromptToast;

    workspace
        .update(cx, |workspace, cx| {
            let id = NotificationId::unique::<ClaudeQuickPromptToast>();
            let mut toast =
                Toast::new(id, message).on_click("Show", move |_, cx| show_terminal(terminal, cx));
            if autohide {
                toast = toast.autohide();
            }
            workspace.show_toast(toast, cx);
        })
        .log_err();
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
        claude_launch::tests::{
            add_project_worktree, init_claude_workspace, resolve_spawn, set_global_tasks,
        },
        claude_session_store::tests::{init_store, listed},
        claude_sessions::Host,
        tests::{add_display_only_terminal, init_test_with_window},
    };
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use util::path;
    use workspace::SplitDirection;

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

    /// Waits for a shell to be spawned, which real time passes for.
    async fn wait_until_closed(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        for _ in 0..1000 {
            cx.run_until_parked();
            if !box_is_open(workspace, cx) {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        cx.run_until_parked();
    }

    /// What must be the same before and after a prompt.
    fn view_of(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (Option<gpui::FocusHandle>, Vec<Option<EntityId>>) {
        cx.update(|window, cx| {
            let workspace = workspace.read(cx);
            let active_items = workspace
                .panes()
                .iter()
                .map(|pane| pane.read(cx).active_item().map(|item| item.item_id()))
                .collect();
            (window.focused(cx), active_items)
        })
    }

    fn command_line(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> String {
        cx.update(|_, cx| {
            let terminal = view.read(cx).terminal.read(cx);
            let task = &terminal.task().unwrap().spawned_task;
            task.args.last().unwrap().clone()
        })
    }

    #[gpui::test]
    async fn test_enter_starts_claude_code_in_the_background(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        // `echo` stands in for Claude Code, which tests must never start.
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "echo", "args": ["--flag"] }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("echo"));
        let (pane, _terminal, other) =
            add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let before = view_of(&workspace, &mut cx);

        let modal = open_box(&workspace, "fix it", &mut cx);
        assert_eq!(message(&modal, &mut cx), STARTS_CLAUDE_CODE_HINT);
        confirm(&modal, &mut cx);
        confirm(&modal, &mut cx);
        drop(modal);
        wait_until_closed(&workspace, &mut cx).await;

        assert!(!box_is_open(&workspace, &mut cx));
        assert!(view_of(&workspace, &mut cx) == before);
        cx.update(|window, cx| assert!(other.focus_handle(cx).is_focused(window)));
        let views = terminals(&workspace, &mut cx);
        assert_eq!(views.len(), 2);
        let started = views.into_iter().find(|view| view != &other).unwrap();
        let command_line = command_line(&started, &mut cx);
        assert!(
            command_line.ends_with("echo --flag -- 'fix it'"),
            "{command_line}"
        );
        cx.update(|_, cx| {
            assert!(pane.read(cx).index_for_item(&started).is_some());
            let bounds = started
                .read(cx)
                .terminal
                .read(cx)
                .last_content()
                .terminal_bounds;
            assert!(bounds.num_lines() > 6, "{}", bounds.num_lines());
            assert_eq!(workspace.read(cx).notification_ids().len(), 1);
            let inventory = project
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .unwrap();
            assert!(inventory.read(cx).last_scheduled_task(None).is_none());
        });

        cx.update(|_, cx| show_terminal(started.entity_id(), cx));
        cx.run_until_parked();
        cx.update(|window, cx| assert!(started.focus_handle(cx).is_focused(window)));
    }

    #[gpui::test]
    async fn test_failure_to_start_keeps_the_prompt(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        set_global_tasks(
            &project,
            json!([{
                "label": "Claude Code",
                "command": "echo",
                "shell": { "program": "/nonexistent-shell" },
            }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("echo"));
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
        for _ in 0..1000 {
            cx.run_until_parked();
            if message(&modal, &mut cx) != STARTS_CLAUDE_CODE_HINT {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }

        let message = message(&modal, &mut cx);
        assert!(
            message.starts_with("Could not start Claude Code: "),
            "{message}"
        );
        assert!(box_is_open(&workspace, &mut cx));
        assert!(terminals(&workspace, &mut cx).is_empty());
        modal.read_with(&mut cx, |modal, cx| {
            assert_eq!(modal.editor.read(cx).text(cx), "fix it");
            assert!(!modal.busy);
        });
    }

    #[gpui::test]
    async fn test_title_only_match_is_submitted_only_once_confirmed(cx: &mut TestAppContext) {
        let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
        let runner = init_store(cx);
        add_project_worktree(&project, json!({}), cx).await;
        set_global_tasks(
            &project,
            json!([{ "label": "Claude Code", "command": "echo" }]),
            cx,
        );
        let spawn = resolve_spawn(&workspace, window_handle, None, cx).await;
        assert_eq!(spawn.command.as_deref(), Some("echo"));
        let (_pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        // Claude Code stays an inactive tab while the other terminal is used.
        add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, _| {
            terminal.breadcrumb_text = "\u{2733} Fix the tests".into();
        });
        let before = view_of(&workspace, &mut cx);

        let submitted: &[&[u8]] = &[b"fix the tests now", b"\r"];
        let pasted: &[&[u8]] = &[b"fix the tests now"];
        let nothing: &[&[u8]] = &[];
        for (outcome, expected, toasts) in [
            (
                PollOutcome::Listed(vec![listed("Fix the tests", path!("/project"))]),
                submitted,
                0,
            ),
            (
                PollOutcome::Listed(vec![listed("Fix the tests", path!("/elsewhere"))]),
                pasted,
                1,
            ),
            (PollOutcome::Failed("timed out".into()), pasted, 1),
            (PollOutcome::NotInstalled, pasted, 1),
            // Last, because it starts a session that the next case would find.
            (
                PollOutcome::Listed(vec![listed("Other", path!("/project"))]),
                nothing,
                1,
            ),
        ] {
            runner.push(outcome);
            let modal = open_box(&workspace, "fix\nthe\r\ntests\u{1b}\u{3}\t now", &mut cx);
            assert_eq!(message(&modal, &mut cx), "");
            confirm(&modal, &mut cx);
            assert_eq!(message(&modal, &mut cx), SENDING);
            confirm(&modal, &mut cx);
            drop(modal);
            wait_until_closed(&workspace, &mut cx).await;

            assert!(!box_is_open(&workspace, &mut cx));
            let mut input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
            // A confirmed prompt keeps its line breaks, as with any session.
            if expected == submitted {
                input[0] = b"fix the tests now".to_vec();
            }
            assert_eq!(input, expected);
            assert!(view_of(&workspace, &mut cx) == before);
            let shown = cx.update(|_, cx| workspace.read(cx).notification_ids().len());
            assert_eq!(shown, toasts);
            cx.update(|_, cx| {
                workspace.update(cx, |workspace, cx| workspace.clear_all_notifications(cx))
            });
        }

        assert_eq!(runner.calls(), vec![(Host::Local, LIVENESS_TIMEOUT); 5]);
        assert_eq!(terminals(&workspace, &mut cx).len(), 3);
        cx.update(|window, cx| assert!(!view.focus_handle(cx).is_focused(window)));
    }

    #[gpui::test]
    async fn test_task_in_another_split_is_submitted_to_without_moving(cx: &mut TestAppContext) {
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
                start_claude_code(
                    workspace.downgrade(),
                    None,
                    RevealStrategy::Always,
                    window,
                    cx,
                )
            })
            .unwrap()
            .await
            .unwrap();
        let terminal = view.read_with(cx, |view, _| view.terminal.clone());
        window_handle
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let pane = workspace.active_pane().clone();
                    let split = workspace.split_pane(pane, SplitDirection::Right, window, cx);
                    window.focus(&split.focus_handle(cx), cx);
                })
            })
            .unwrap();
        add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let before = view_of(&workspace, &mut cx);

        let modal = open_box(&workspace, "fix it", &mut cx);
        assert_eq!(message(&modal, &mut cx), "");
        confirm(&modal, &mut cx);
        drop(modal);
        cx.run_until_parked();

        assert!(!box_is_open(&workspace, &mut cx));
        let input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input, vec![b"fix it".to_vec(), b"\r".to_vec()]);
        assert!(view_of(&workspace, &mut cx) == before);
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
                start_claude_code(
                    workspace.downgrade(),
                    None,
                    RevealStrategy::Always,
                    window,
                    cx,
                )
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
