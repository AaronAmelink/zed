//! The tab that lists all running Claude Code sessions.

use crate::{
    claude_close::{can_close, close_session},
    claude_code::ClaudeState,
    claude_jump::open_session,
    claude_launch::start_claude_code,
    claude_session_store::{ClaudeSessionStore, milliseconds_since_epoch},
    claude_sessions::{ClaudeSession, Host, SessionKey},
};
use gpui::{
    App, ClipboardItem, Context, EntityId, EventEmitter, FocusHandle, Focusable, PromptLevel,
    Render, ScrollHandle, SharedString, Subscription, WeakEntity, WeakFocusHandle, Window,
};
use std::{cmp::Reverse, path::Path};
use task::RevealStrategy;
use ui::{SpinnerLabel, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, WeakItemHandle},
};
use zed_actions::claude_code::{CloseSession, OpenSession, RefreshBoard, ToggleBoard};

const HOOKS_HINT: &str =
    "Add Claude Code hooks to see tool calls here. The zed-custom plugin only sends edits.";
/// The plugin already sends the edits, so these hooks leave them out.
const ALL_BUT_EDIT_TOOLS: &str = "^(?!(Edit|Write|MultiEdit)$).*";
/// Always succeeds and prints nothing, because Claude reads what some hooks
/// print.
const HOOK_COMMAND: &str =
    r#"if [ -n "$ZED_CUSTOM_CLAUDE" ]; then "$ZED_CUSTOM_CLAUDE" hook >/dev/null; fi; exit 0"#;

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(toggle);
    })
    .detach();
}

fn toggle(
    workspace: &mut Workspace,
    _: &ToggleBoard,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace.items_of_type::<ClaudeBoard>(cx).next();
    if let Some(board) = &existing
        && board.focus_handle(cx).contains_focused(window, cx)
    {
        let Some((item, focus)) = &board.read(cx).return_to else {
            return;
        };
        let item = item.as_ref().and_then(|item| item.upgrade());
        let focus = focus.as_ref().and_then(|focus| focus.upgrade());
        if let Some(item) = item {
            workspace.activate_item(item.as_ref(), true, true, window, cx);
        }
        if let Some(focus) = focus {
            window.focus(&focus, cx);
        }
        return;
    }
    let return_to = (
        workspace
            .active_item(cx)
            .filter(|item| item.downcast::<ClaudeBoard>().is_none())
            .map(|item| item.downgrade_item()),
        window.focused(cx).map(|focus| focus.downgrade()),
    );
    let board = match existing {
        Some(board) => {
            workspace.activate_item(&board, true, true, window, cx);
            board
        }
        None => {
            let weak_workspace = cx.weak_entity();
            let board = cx.new(|cx| ClaudeBoard::new(weak_workspace, window, cx));
            workspace.add_item_to_active_pane(Box::new(board.clone()), None, true, window, cx);
            board
        }
    };
    board.update(cx, |board, _| board.return_to = Some(return_to));
}

/// The JSON to merge into `~/.claude/settings.json`.
fn hook_settings_json() -> String {
    let hooks = serde_json::json!([{
        "type": "command",
        "command": HOOK_COMMAND,
        "timeout": 5,
    }]);
    let tool_event = serde_json::json!([{ "matcher": ALL_BUT_EDIT_TOOLS, "hooks": hooks }]);
    let other_event = serde_json::json!([{ "hooks": hooks }]);
    let settings = serde_json::json!({
        "hooks": {
            "PreToolUse": tool_event,
            "PostToolUse": tool_event,
            "Notification": other_event,
            "UserPromptSubmit": other_event,
            "Stop": other_event,
            "SubagentStop": other_event,
            "SessionStart": other_event,
            "SessionEnd": other_event,
        }
    });
    format!("{settings:#}")
}

fn section(state: ClaudeState) -> (usize, &'static str) {
    match state {
        ClaudeState::NeedsAttention => (0, "Waiting for you"),
        ClaudeState::Working => (1, "Working"),
        ClaudeState::Idle => (2, "Idle"),
    }
}

/// By section, then those with a terminal in Zed, then the newest.
fn in_board_order(sessions: &[ClaudeSession]) -> Vec<ClaudeSession> {
    let mut rows = sessions.to_vec();
    rows.sort_by_key(|session| {
        (
            section(session.state).0,
            session.terminal.is_none(),
            Reverse(session.started_at),
        )
    });
    rows
}

fn format_age(milliseconds: u64) -> String {
    let minutes = milliseconds / 60_000;
    let hours = minutes / 60;
    let days = hours / 24;
    if minutes < 60 {
        format!("{minutes}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 30 {
        format!("{days}d")
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

/// The home directory of a remote host isn't known here, so its usual places
/// are recognized.
fn with_tilde(folder: &str, host: &Host, local_home: &Path) -> String {
    let rest = match host {
        Host::Local => local_home
            .to_str()
            .and_then(|home| folder.strip_prefix(home)),
        Host::Remote(_) => ["/home/", "/Users/"]
            .iter()
            .find_map(|parent| folder.strip_prefix(parent))
            .map(|rest| rest.find('/').map_or("", |slash| &rest[slash..])),
    };
    match rest {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => folder.to_string(),
    }
}

fn row_details(
    session: &ClaudeSession,
    remote_name: Option<&str>,
    now: u64,
    local_home: &Path,
) -> String {
    let mut details = vec![session.doing.clone()];
    if let Some(folder) = &session.folder {
        details.push(with_tilde(folder, &session.host, local_home));
    }
    if session.host != Host::Local
        && let Some(remote_name) = remote_name
    {
        details.push(remote_name.to_string());
    }
    if session.background {
        details.push("background".into());
    } else if session.terminal.is_none() {
        details.push("outside Zed".into());
    }
    if let Some(started_at) = session.started_at {
        details.push(format_age(now.saturating_sub(started_at)));
    }
    details.join(" · ")
}

pub struct ClaudeBoard {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    selected: Option<(SessionKey, Option<EntityId>)>,
    return_to: Option<(Option<Box<dyn WeakItemHandle>>, Option<WeakFocusHandle>)>,
    visible: bool,
    scroll_handle: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl ClaudeBoard {
    fn new(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = ClaudeSessionStore::global(cx);
        let board = cx.entity_id();
        let subscriptions = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    cx.notify();
                } else {
                    this.set_visible(false, cx);
                }
            }),
            cx.on_release(move |_, cx| {
                cx.defer(move |cx| {
                    ClaudeSessionStore::global(cx)
                        .update(cx, |store, cx| store.set_board_visible(board, false, cx));
                });
            }),
        ];
        Self {
            workspace,
            focus_handle: cx.focus_handle(),
            selected: None,
            return_to: None,
            visible: false,
            scroll_handle: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        let board = cx.entity_id();
        cx.defer(move |cx| {
            ClaudeSessionStore::global(cx)
                .update(cx, |store, cx| store.set_board_visible(board, visible, cx));
        });
    }

    fn rows(&self, cx: &App) -> Vec<ClaudeSession> {
        in_board_order(ClaudeSessionStore::global(cx).read(cx).sessions())
    }

    /// Follows the selected session, whose key changes when a terminal turns
    /// out to run a listed session.
    fn selected_index(&self, rows: &[ClaudeSession]) -> usize {
        let Some((key, terminal)) = &self.selected else {
            return 0;
        };
        rows.iter()
            .position(|session| &session.key == key)
            .or_else(|| {
                rows.iter()
                    .position(|session| terminal.is_some() && session.terminal == *terminal)
            })
            .unwrap_or(0)
    }

    fn select(&mut self, offset: impl FnOnce(usize, usize) -> usize, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if rows.is_empty() {
            return;
        }
        let index = offset(self.selected_index(&rows), rows.len() - 1);
        if let Some(session) = rows.get(index) {
            self.selected = Some((session.key.clone(), session.terminal));
            self.scroll_handle.scroll_to_item(index);
            cx.notify();
        }
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        if let Some(session) = rows.get(self.selected_index(&rows)) {
            open_session(session.key.clone(), session.terminal, cx);
        }
    }

    fn close_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let Some(session) = rows.get(self.selected_index(&rows)).cloned() else {
            return;
        };
        if session.state != ClaudeState::Working || !can_close(&session) {
            self.close(session, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("\"{}\" is still working. Close it?", session.name),
            Some("Its conversation is kept."),
            &["Close", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |this, cx| this.close(session, cx)).ok();
            }
        })
        .detach();
    }

    /// Selects a neighbor of the closed session, so that the selection doesn't
    /// jump to the first row once the session is gone.
    fn close(&mut self, session: ClaudeSession, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let index = self.selected_index(&rows);
        if can_close(&session)
            && rows.get(index).is_some_and(|row| row.key == session.key)
            && let Some(neighbor) = rows
                .get(index + 1)
                .or_else(|| rows.get(index.checked_sub(1)?))
        {
            self.selected = Some((neighbor.key.clone(), neighbor.terminal));
        }
        close_session(session, cx);
        cx.notify();
    }

    fn start_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let start = start_claude_code(workspace.clone(), None, RevealStrategy::Always, window, cx);
        cx.spawn(async move |_, cx| {
            if let Err(error) = start.await {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.show_error(format!("Could not start Claude Code: {error:#}"), cx)
                    })
                    .log_err();
            }
        })
        .detach();
    }

    fn render_header(&self, rows: &[ClaudeSession], cx: &mut Context<Self>) -> impl IntoElement {
        let count = |state| rows.iter().filter(|row| row.state == state).count();
        let totals = format!(
            "{} waiting · {} working · {} idle",
            count(ClaudeState::NeedsAttention),
            count(ClaudeState::Working),
            count(ClaudeState::Idle)
        );
        let updated = ClaudeSessionStore::global(cx)
            .read(cx)
            .last_updated()
            .map(|updated| format!("Updated {}s ago", updated.elapsed().as_secs()));
        h_flex()
            .px_3()
            .py_1()
            .gap_2()
            .justify_between()
            .child(Label::new(totals))
            .child(
                h_flex()
                    .gap_2()
                    .children(updated.map(|updated| {
                        Label::new(updated)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    }))
                    .child(Button::new("refresh-claude-sessions", "Refresh").on_click(
                        |_, window, cx| window.dispatch_action(Box::new(RefreshBoard), cx),
                    )),
            )
    }

    fn render_row(
        &self,
        index: usize,
        session: &ClaudeSession,
        is_selected: bool,
        details: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let icon = match session.state {
            ClaudeState::NeedsAttention => Icon::new(IconName::Warning)
                .size(IconSize::Small)
                .color(Color::Warning)
                .into_any_element(),
            ClaudeState::Working => SpinnerLabel::new().into_any_element(),
            ClaudeState::Idle => Icon::new(IconName::Circle)
                .size(IconSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        };
        let key = session.key.clone();
        let terminal = session.terminal;
        let close_button = can_close(session).then(|| {
            let key = key.clone();
            IconButton::new(("close-claude-session", index), IconName::Close)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .tooltip(Tooltip::for_action_title("Close Session", &CloseSession))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.selected = Some((key.clone(), terminal));
                    this.close_selected(window, cx);
                }))
        });
        h_flex()
            .id(("claude-session", index))
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .when(is_selected, |row| {
                row.bg(cx.theme().colors().ghost_element_selected)
            })
            .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = Some((key.clone(), terminal));
                this.open_selected(cx);
            }))
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(SharedString::from(session.name.clone())).truncate())
                    .child(
                        Label::new(details)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .children(close_button)
    }
}

impl EventEmitter<()> for ClaudeBoard {}

impl Focusable for ClaudeBoard {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ClaudeBoard {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _: &App) -> SharedString {
        "Claude Sessions".into()
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_visible(false, cx);
    }

    fn added_to_workspace(
        &mut self,
        _: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = window.root::<workspace::MultiWorkspace>().flatten() else {
            return;
        };
        let subscription = cx.observe(&multi_workspace, |this, multi_workspace, cx| {
            if this.workspace.upgrade().as_ref() != Some(multi_workspace.read(cx).workspace()) {
                this.set_visible(false, cx);
            }
        });
        self._subscriptions.push(subscription);
    }
}

impl Render for ClaudeBoard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Only the visible item of a pane is rendered.
        if window.is_window_active() {
            self.set_visible(true, cx);
        }
        let rows = self.rows(cx);
        let selected = self.selected_index(&rows);
        let now = milliseconds_since_epoch();
        let local_home = util::paths::home_dir();
        let store = ClaudeSessionStore::global(cx);
        let problems = store
            .read(cx)
            .problems()
            .map(|problem| SharedString::from(problem.to_string()))
            .collect::<Vec<_>>();
        let has_reported_turns = store.read(cx).has_reported_turns();

        // The rows are the first children, so that their indices are the
        // ones to scroll to.
        let mut list = Vec::new();
        let mut previous_state = None;
        for (index, session) in rows.iter().enumerate() {
            let heading = (previous_state != Some(session.state)).then(|| {
                let count = rows.iter().filter(|row| row.state == session.state).count();
                let color = if session.state == ClaudeState::NeedsAttention {
                    Color::Warning
                } else {
                    Color::Muted
                };
                div().px_3().pt_2().child(
                    Label::new(format!("{} ({count})", section(session.state).1))
                        .size(LabelSize::Small)
                        .color(color),
                )
            });
            previous_state = Some(session.state);
            let details = if store.read(cx).is_removing(session) {
                "Closing".to_string()
            } else {
                row_details(
                    session,
                    store.read(cx).host_name(&session.host),
                    now,
                    local_home,
                )
            };
            list.push(v_flex().children(heading).child(self.render_row(
                index,
                session,
                index == selected,
                details,
                cx,
            )));
        }

        v_flex()
            .key_context("ClaudeBoard")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| {
                this.select(|index, last| (index + 1).min(last), cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| {
                this.select(|index, _| index.saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|this, _: &menu::SelectFirst, _, cx| this.select(|_, _| 0, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectLast, _, cx| this.select(|_, last| last, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenSession, _, cx| this.open_selected(cx)))
            .on_action(
                cx.listener(|this, _: &CloseSession, window, cx| this.close_selected(window, cx)),
            )
            .on_action(cx.listener(|_, _: &RefreshBoard, _, cx| {
                cx.defer(|cx| {
                    ClaudeSessionStore::global(cx).update(cx, |store, cx| store.poll_now(cx))
                });
            }))
            .child(self.render_header(&rows, cx))
            .children(problems.into_iter().map(|problem| {
                div().px_3().child(
                    Label::new(problem)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            }))
            .when(rows.is_empty(), |board| {
                board.child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(Label::new("No Claude Code sessions").color(Color::Muted))
                        .child(
                            Button::new("start-claude-code", "Start Claude Code").on_click(
                                cx.listener(|this, _, window, cx| this.start_session(window, cx)),
                            ),
                        ),
                )
            })
            .when(!rows.is_empty(), |board| {
                board.child(
                    v_flex()
                        .id("claude-sessions")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .children(list),
                )
            })
            .when(!has_reported_turns, |board| {
                board.child(
                    h_flex()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .child(
                            Label::new(HOOKS_HINT)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(
                            Button::new("copy-claude-hooks", "Copy hook settings").on_click(
                                |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        hook_settings_json(),
                                    ))
                                },
                            ),
                        ),
                )
            })
    }
}

#[cfg(test)]
#[path = "claude_board_tests.rs"]
mod tests;
