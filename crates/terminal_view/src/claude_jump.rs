//! Taking the user to a Claude Code session.

use crate::{
    claude_code::{ATTACH_TASK_PREFIX, ClaudeCodeMonitor, reveal_terminal},
    claude_session_store::{ClaudeSessionStore, host_of, open_workspaces},
    claude_sessions::{ClaudeSession, SessionKey},
    terminal_panel::TerminalPanel,
};
use anyhow::Context as _;
use gpui::{App, Entity, EntityId, TaskExt as _, WindowHandle};
use task::{RevealTarget, SpawnInTerminal, TaskId};
use util::ResultExt as _;
use workspace::{MultiWorkspace, Toast, Workspace, notifications::NotificationId};

const OUTSIDE_ZED: &str = "This session runs in a terminal outside Zed";
const NO_PROJECT_ON_HOST: &str = "No open project is on the host of this session";

/// Reveals the session's terminal, or attaches to it when it runs in the
/// background.
pub(crate) fn open_session(key: SessionKey, terminal: Option<EntityId>, cx: &mut App) {
    cx.defer(move |cx| {
        let Some(store) = ClaudeSessionStore::try_global(cx) else {
            return;
        };
        let session = store
            .read(cx)
            .sessions()
            .iter()
            .find(|session| {
                session.key == key || (terminal.is_some() && session.terminal == terminal)
            })
            .cloned();
        let Some(session) = session else {
            return;
        };
        match (session.terminal, &session.attach_id) {
            (Some(view_id), _) => show_terminal(view_id, cx),
            (None, Some(attach_id)) if session.background => {
                attach(&session, attach_id.clone(), cx)
            }
            _ => show_problem(OUTSIDE_ZED, cx),
        }
    });
}

/// Brings the window, workspace and tab of a terminal to the front.
pub(crate) fn show_terminal(view_id: EntityId, cx: &mut App) {
    cx.defer(move |cx| {
        let Some((view, window)) = ClaudeCodeMonitor::try_global(cx)
            .and_then(|monitor| monitor.read(cx).view_in_window(view_id))
        else {
            return;
        };
        let Some(window) = window.downcast::<MultiWorkspace>() else {
            return;
        };
        cx.activate(true);
        window
            .update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                let Some(workspace) = view.read(cx).workspace.upgrade() else {
                    return;
                };
                multi_workspace.activate(workspace.clone(), None, window, cx);
                workspace.update(cx, |workspace, cx| {
                    reveal_terminal(workspace, &view, window, cx)
                });
            })
            .log_err();
    });
}

/// The workspace the user is looking at first, then all others.
pub(crate) fn workspaces_by_preference(
    cx: &App,
) -> Vec<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    let active_window = cx
        .active_window()
        .and_then(|window| window.downcast::<MultiWorkspace>());
    let current = active_window.and_then(|window| {
        let workspace = window.read(cx).ok()?.workspace().clone();
        Some((window, workspace))
    });
    let mut workspaces = open_workspaces(cx);
    workspaces.sort_by_key(|(_, workspace)| {
        current
            .as_ref()
            .is_none_or(|(_, current)| current != workspace)
    });
    workspaces
}

pub(crate) fn show_problem(message: &'static str, cx: &mut App) {
    struct ClaudeSessionProblem;

    let Some((_, workspace)) = workspaces_by_preference(cx).into_iter().next() else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        let id = NotificationId::unique::<ClaudeSessionProblem>();
        workspace.show_toast(Toast::new(id, message).autohide(), cx);
    });
}

pub(crate) fn attach_task(attach_id: &str, session_name: &str) -> SpawnInTerminal {
    let label = format!("Claude: {session_name}");
    let args = vec!["attach".to_string(), attach_id.to_string()];
    SpawnInTerminal {
        id: TaskId(format!("{ATTACH_TASK_PREFIX}{attach_id}")),
        full_label: label.clone(),
        label,
        command: Some("claude".into()),
        command_label: format!("claude attach {attach_id}"),
        args,
        use_new_terminal: true,
        allow_concurrent_runs: true,
        reveal_target: RevealTarget::Center,
        show_command: true,
        show_summary: true,
        ..SpawnInTerminal::default()
    }
}

fn attach(session: &ClaudeSession, attach_id: String, cx: &mut App) {
    let target = workspaces_by_preference(cx)
        .into_iter()
        .find(|(_, workspace)| {
            host_of(workspace.read(cx).project().read(cx), cx).as_ref() == Some(&session.host)
        });
    let Some((window, workspace)) = target else {
        show_problem(NO_PROJECT_ON_HOST, cx);
        return;
    };
    let store = ClaudeSessionStore::global(cx);
    let started = store.update(cx, |store, _| store.attaching.insert(attach_id.clone()));
    if !started {
        return;
    }
    let spawn = attach_task(&attach_id, &session.name);
    cx.activate(true);
    window
        .update(cx, |multi_workspace, window, cx| {
            window.activate_window();
            multi_workspace.activate(workspace.clone(), None, window, cx);
            let workspace = workspace.downgrade();
            window
                .spawn(cx, async move |cx| {
                    let spawned = async {
                        let panel = workspace
                            .update(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))?
                            .context("the terminal panel is not available")?;
                        panel
                            .update_in(cx, |panel, window, cx| {
                                panel.spawn_task(&spawn, window, cx)
                            })?
                            .await
                    }
                    .await;
                    cx.update(|_, cx| {
                        store.update(cx, |store, _| store.attaching.remove(&attach_id));
                    })?;
                    if let Err(error) = spawned {
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_error(format!("Could not attach: {error:#}"), cx)
                        })?;
                    }
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
        })
        .log_err();
}
