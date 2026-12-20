use anyhow::Result;
use gpui::{
    Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Subscription,
    Pixels, Size, Task, WeakEntity, Window, size,
};
use task::{HideStrategy, SpawnInTerminal};
use terminal::Terminal;
use ui::prelude::*;
use workspace::{ModalView, Workspace};

use crate::TerminalView;

/// A task terminal shown in a window-sized overlay over the editor, like a
/// floating terminal in Neovim. It closes once its process exits successfully.
pub struct FloatingTerminal {
    terminal_view: Entity<TerminalView>,
    _terminal_subscription: Subscription,
}

impl FloatingTerminal {
    pub(crate) fn spawn(
        workspace: &mut Workspace,
        mut spawn_task: SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<WeakEntity<Terminal>>> {
        // An overlay that stays open after its program quits just gets in the way,
        // but a failure is kept on screen so its output can be read.
        if spawn_task.hide == HideStrategy::Never {
            spawn_task.hide = HideStrategy::OnSuccess;
        }

        let project = workspace.project().downgrade();
        cx.spawn_in(window, async move |workspace, cx| {
            let terminal = project
                .update(cx, |project, cx| {
                    project.create_terminal_task(spawn_task, cx)
                })?
                .await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let weak_workspace = workspace.weak_handle();
                let database_id = workspace.database_id();
                let project = workspace.project().downgrade();
                let terminal = terminal.clone();
                workspace.toggle_modal(window, cx, move |window, cx| {
                    let terminal_view = cx.new(|cx| {
                        TerminalView::new(
                            terminal.clone(),
                            weak_workspace,
                            database_id,
                            project,
                            window,
                            cx,
                        )
                    });
                    let terminal_subscription = cx.subscribe(&terminal, |_, _, event, cx| {
                        if let terminal::Event::CloseTerminal = event {
                            cx.emit(DismissEvent);
                        }
                    });
                    Self {
                        terminal_view,
                        _terminal_subscription: terminal_subscription,
                    }
                });
            })?;

            Ok(terminal.downgrade())
        })
    }
}

impl EventEmitter<DismissEvent> for FloatingTerminal {}

impl Focusable for FloatingTerminal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.terminal_view.focus_handle(cx)
    }
}

impl ModalView for FloatingTerminal {}

/// The size of a floating overlay hosted in the modal layer.
pub fn floating_overlay_size(window: &Window) -> Size<Pixels> {
    let viewport = window.viewport_size();
    // The modal layer places modals 5rem below the top of the window, so the
    // height leaves room for that offset plus a matching gap at the bottom.
    let offset = rems(5.).to_pixels(window.rem_size());
    size(
        viewport.width * 0.9,
        (viewport.height * 0.85).min(viewport.height - offset * 2.),
    )
}

impl Render for FloatingTerminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlay_size = floating_overlay_size(window);

        v_flex()
            .elevation_3(cx)
            .overflow_hidden()
            .w(overlay_size.width)
            .h(overlay_size.height)
            .child(self.terminal_view.clone())
    }
}
