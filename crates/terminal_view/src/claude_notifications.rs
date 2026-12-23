//! A desktop notification when a Claude Code session starts waiting for the
//! user.

use crate::{
    claude_code::ClaudeState,
    claude_jump::open_session,
    claude_sessions::{ClaudeSession, SessionKey},
};
use gpui::{App, EntityId, Global, SharedString};
use settings::{RegisterSetting, Settings};

#[derive(RegisterSetting)]
struct ClaudeCodeSettings {
    notify_when_waiting: bool,
}

impl Settings for ClaudeCodeSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            notify_when_waiting: content
                .claude_code
                .as_ref()
                .and_then(|claude_code| claude_code.notify_when_waiting)
                .unwrap_or(true),
        }
    }
}

/// gpui has a single handler for responses to system notifications, and the
/// agent panel's router owns it. That crate depends on this one, so it hands
/// its router over instead.
#[derive(Clone, Copy)]
pub struct SystemNotifier {
    pub show: fn(&mut App, SharedString, SharedString, SharedString, Box<dyn FnOnce(&mut App)>),
    pub dismiss: fn(&mut App, SharedString),
}

impl Global for SystemNotifier {}

pub fn set_system_notifier(notifier: SystemNotifier, cx: &mut App) {
    cx.set_global(notifier);
}

struct Alert {
    key: SessionKey,
    terminal: Option<EntityId>,
    /// Of the notification on screen.
    tag: Option<SharedString>,
}

/// The sessions that are waiting, so that each gets one notification per wait.
#[derive(Default)]
pub(crate) struct Alerts {
    waiting: Vec<Alert>,
    shown: u64,
}

impl Alerts {
    pub fn update(
        &mut self,
        sessions: &[ClaudeSession],
        focused: Option<EntityId>,
        already_known: impl Fn(&ClaudeSession) -> bool,
        cx: &mut App,
    ) {
        let mut previous = std::mem::take(&mut self.waiting);
        for session in sessions {
            if session.state != ClaudeState::NeedsAttention {
                continue;
            }
            let is_focused = session.terminal.is_some() && session.terminal == focused;
            // A terminal's session changes its key once `claude` lists it.
            let position = previous.iter().position(|alert| {
                alert.key == session.key
                    || (alert.terminal.is_some() && alert.terminal == session.terminal)
            });
            let tag = match position {
                Some(position) => {
                    let tag = previous.swap_remove(position).tag;
                    if is_focused {
                        dismiss(tag, cx);
                        None
                    } else {
                        tag
                    }
                }
                None if is_focused || already_known(session) => None,
                None => self.show(session, cx),
            };
            self.waiting.push(Alert {
                key: session.key.clone(),
                terminal: session.terminal,
                tag,
            });
        }
        for alert in previous {
            dismiss(alert.tag, cx);
        }
    }

    fn show(&mut self, session: &ClaudeSession, cx: &mut App) -> Option<SharedString> {
        if !ClaudeCodeSettings::get_global(cx).notify_when_waiting {
            return None;
        }
        let notifier = *cx.try_global::<SystemNotifier>()?;
        self.shown += 1;
        let tag = SharedString::from(format!("claude-code-{}", self.shown));
        let body = match &session.folder {
            Some(folder) => format!("{} · {folder}", session.doing),
            None => session.doing.clone(),
        };
        let key = session.key.clone();
        let terminal = session.terminal;
        (notifier.show)(
            cx,
            tag.clone(),
            format!("{} needs you", session.name).into(),
            body.into(),
            Box::new(move |cx| {
                cx.activate(true);
                open_session(key, terminal, cx);
            }),
        );
        Some(tag)
    }
}

fn dismiss(tag: Option<SharedString>, cx: &mut App) {
    if let Some(tag) = tag
        && let Some(notifier) = cx.try_global::<SystemNotifier>().copied()
    {
        (notifier.dismiss)(cx, tag);
    }
}
