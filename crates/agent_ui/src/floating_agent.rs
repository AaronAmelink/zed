use acp_thread::ThreadStatus;
use gpui::{
    Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render,
    WeakEntity, Window,
};
use terminal_view::floating_terminal::floating_overlay_size;
use ui::prelude::*;
use workspace::{
    ModalView, Workspace,
    dock::Dock,
};

use crate::{
    AgentPanel, AgentThreadSource, ConversationView, ToggleFloatingAgent,
    completion_provider::AgentContextSource,
};

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ToggleFloatingAgent, window, cx| {
            toggle(workspace, window, cx);
        });
    })
    .detach();
}

/// The agent panel's active conversation shown in an overlay over the editor.
/// The conversation stays owned by the panel; the overlay only renders it.
pub struct FloatingAgent {
    conversation_view: Entity<ConversationView>,
    workspace: WeakEntity<Workspace>,
    dock_to_reopen: Option<WeakEntity<Dock>>,
}

fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if workspace.active_modal::<FloatingAgent>(cx).is_some() {
        workspace.hide_modal(window, cx);
        return;
    }

    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };

    let selection = AgentContextSource::from_focused(workspace, window, cx)
        .and_then(|source| source.read_selection(workspace, false, cx));

    let has_conversation = panel.read(cx).active_conversation_view().is_some();
    if !has_conversation {
        panel.update(cx, |panel, cx| {
            panel.activate_new_thread(false, AgentThreadSource::AgentPanel, window, cx);
        });
    }
    let Some(conversation_view) = panel.read(cx).active_conversation_view().cloned() else {
        return;
    };

    // The same conversation can't be drawn in the dock and the overlay at once.
    let panel_dock = workspace
        .all_docks()
        .into_iter()
        .find(|dock| {
            let dock = dock.read(cx);
            dock.is_open()
                && dock
                    .visible_panel()
                    .is_some_and(|visible| visible.panel_id() == panel.entity_id())
        })
        .cloned();
    if let Some(dock) = &panel_dock {
        dock.update(cx, |dock, cx| dock.set_open(false, window, cx));
    }

    let weak_workspace = cx.weak_entity();
    let dock_to_reopen = panel_dock.map(|dock| dock.downgrade());
    workspace.toggle_modal(window, cx, move |_window, _cx| {
        FloatingAgent {
            conversation_view,
            workspace: weak_workspace,
            dock_to_reopen,
        }
    });

    if let Some(selection) = selection
        && let Some(floating_agent) = workspace.active_modal::<FloatingAgent>(cx)
    {
        let conversation_view = floating_agent.read(cx).conversation_view.clone();
        cx.defer_in(window, move |_, window, cx| {
            conversation_view.update(cx, |conversation_view, cx| {
                conversation_view.insert_selection(selection, window, cx);
            });
        });
    }
}

impl FloatingAgent {
    fn should_dismiss_on_escape(&self, cx: &App) -> bool {
        let Some(thread_view) = self.conversation_view.read(cx).active_thread() else {
            return true;
        };
        let thread_view = thread_view.read(cx);
        thread_view.editing_message.is_none()
            && !thread_view.thread_search_visible
            && thread_view.message_editor.read(cx).is_empty(cx)
            && thread_view.thread.read(cx).status() != ThreadStatus::Generating
    }
}

impl EventEmitter<DismissEvent> for FloatingAgent {}

impl Focusable for FloatingAgent {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.conversation_view.read(cx).activation_focus_handle(cx)
    }
}

impl ModalView for FloatingAgent {
    fn on_before_dismiss(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        if let Some(dock) = self.dock_to_reopen.take() {
            let workspace = self.workspace.clone();
            cx.defer_in(window, move |_, window, cx| {
                workspace
                    .update(cx, |_, cx| {
                        dock.update(cx, |dock, cx| dock.set_open(true, window, cx))
                            .ok();
                    })
                    .ok();
            });
        }
        workspace::DismissDecision::Dismiss(true)
    }
}

impl Render for FloatingAgent {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlay_size = floating_overlay_size(window);

        v_flex()
            .key_context("FloatingAgent")
            .elevation_3(cx)
            .overflow_hidden()
            .w(overlay_size.width)
            .h(overlay_size.height)
            .capture_action(cx.listener(
                |this, _: &editor::actions::Cancel, _window, cx| {
                    if this.should_dismiss_on_escape(cx) {
                        cx.emit(DismissEvent);
                    } else {
                        cx.propagate();
                    }
                },
            ))
            .child(self.conversation_view.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_view::tests::{StubAgentServer, init_test};
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use std::{path::Path, rc::Rc};
    use workspace::MultiWorkspace;

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |multi_workspace, _cx| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);

        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        (workspace, panel, cx)
    }

    fn toggle_floating_agent(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update_in(cx, |_, window, cx| {
            window.dispatch_action(Box::new(ToggleFloatingAgent), cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_toggle_opens_overlay_with_panel_conversation_and_closes(
        cx: &mut TestAppContext,
    ) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let conversation_view = panel
            .read_with(&cx, |panel, _| panel.active_conversation_view().cloned())
            .expect("panel has an active conversation");

        toggle_floating_agent(&workspace, &mut cx);

        let overlay = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<FloatingAgent>(cx)
            })
            .expect("overlay opens");
        overlay.read_with(&cx, |overlay, _| {
            assert_eq!(overlay.conversation_view, conversation_view);
        });
        cx.update(|window, cx| {
            assert!(
                overlay.focus_handle(cx).contains_focused(window, cx),
                "focus moves into the conversation"
            );
        });

        toggle_floating_agent(&workspace, &mut cx);

        workspace.read_with(&cx, |workspace, cx| {
            assert!(workspace.active_modal::<FloatingAgent>(cx).is_none());
        });
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.active_conversation_view(), Some(&conversation_view));
        });
        cx.update(|window, cx| {
            assert!(
                !conversation_view
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx),
                "focus leaves the conversation after closing"
            );
        });
    }

    #[gpui::test]
    async fn test_escape_closes_only_when_message_editor_is_empty(cx: &mut TestAppContext) {
        let (workspace, _panel, mut cx) = setup(cx).await;
        toggle_floating_agent(&workspace, &mut cx);

        let overlay = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_modal::<FloatingAgent>(cx)
            })
            .expect("overlay opens");
        let message_editor = overlay.read_with(&cx, |overlay, cx| {
            overlay
                .conversation_view
                .read(cx)
                .active_thread()
                .expect("active thread")
                .read(cx)
                .message_editor
                .clone()
        });

        message_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("draft", window, cx);
        });
        cx.dispatch_action(editor::actions::Cancel);
        cx.run_until_parked();
        workspace.read_with(&cx, |workspace, cx| {
            assert!(
                workspace.active_modal::<FloatingAgent>(cx).is_some(),
                "a non-empty message editor keeps the overlay open"
            );
        });

        message_editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("", window, cx);
        });
        cx.dispatch_action(editor::actions::Cancel);
        cx.run_until_parked();
        workspace.read_with(&cx, |workspace, cx| {
            assert!(workspace.active_modal::<FloatingAgent>(cx).is_none());
        });
    }
}
