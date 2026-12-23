//! Closing a Claude Code session.

use crate::{
    claude_code::ClaudeCodeMonitor,
    claude_jump::{show_problem, workspaces_by_preference},
    claude_session_store::ClaudeSessionStore,
    claude_sessions::ClaudeSession,
};
use gpui::{App, EntityId};

const OUTSIDE_ZED: &str =
    "This session runs in a terminal outside Zed and has to be closed in that terminal";

/// Other sessions belong to a terminal that Zed doesn't control.
pub(crate) fn can_close(session: &ClaudeSession) -> bool {
    session.attach_id.is_some() || session.terminal.is_some()
}

/// Removes a background session from Claude Code's list, or closes the
/// terminal the session runs in. Claude Code keeps the conversation.
pub(crate) fn close_session(session: ClaudeSession, cx: &mut App) {
    cx.defer(move |cx| match (&session.attach_id, session.terminal) {
        (Some(attach_id), _) => remove_background_session(&session, attach_id.clone(), cx),
        (None, Some(view_id)) => close_terminal(view_id, cx),
        (None, None) => show_problem(OUTSIDE_ZED, cx),
    });
}

fn close_terminal(view_id: EntityId, cx: &mut App) {
    let Some((view, _)) = ClaudeCodeMonitor::try_global(cx)
        .and_then(|monitor| monitor.read(cx).view_in_window(view_id))
    else {
        return;
    };
    let terminal = view.read(cx).terminal.clone();
    terminal.update(cx, |_, cx| cx.emit(terminal::Event::CloseTerminal));
}

fn remove_background_session(session: &ClaudeSession, attach_id: String, cx: &mut App) {
    let Some(store) = ClaudeSessionStore::try_global(cx) else {
        return;
    };
    let removal = store.update(cx, |store, cx| {
        store.remove_background_session(&session.host, attach_id, cx)
    });
    let name = session.name.clone();
    cx.spawn(async move |cx| {
        if let Err(error) = removal.await {
            cx.update(|cx| {
                let Some((_, workspace)) = workspaces_by_preference(cx).into_iter().next() else {
                    log::error!("could not close a Claude Code session: {error:#}");
                    return;
                };
                workspace.update(cx, |workspace, cx| {
                    workspace.show_error(format!("Could not close \"{name}\": {error:#}"), cx)
                });
            });
        }
    })
    .detach();
}
