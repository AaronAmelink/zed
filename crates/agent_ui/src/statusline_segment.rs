use acp_thread::{AcpThread, ThreadStatus};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Subscription, WeakEntity};
use project::DisableAiSettings;
use settings::Settings;
use workspace::{
    Workspace,
    statusline_segments::{
        SegmentTone, StatuslineSegment, StatuslineSegmentHandle, register_statusline_segment,
    },
};
use zed_actions::assistant::ToggleFocus;

use crate::AgentPanel;

pub(crate) fn init(cx: &mut App) {
    register_statusline_segment(
        |workspace, _, cx| {
            let workspace_handle = cx.entity();
            let panel = workspace.panel::<AgentPanel>(cx);
            let segment = cx.new(|cx| AgentStatuslineSegment::new(workspace_handle, panel, cx));
            Some(StatuslineSegmentHandle::new(segment, |segment, cx| {
                segment.segment(cx)
            }))
        },
        cx,
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentState {
    Idle,
    Generating,
    WaitingForInput,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AgentSnapshot {
    state: AgentState,
    model: Option<SharedString>,
    used_tokens: Option<u64>,
    max_tokens: Option<u64>,
    unreviewed_buffers: usize,
}

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn describe(snapshot: &AgentSnapshot) -> StatuslineSegment {
    let (label, tone) = match snapshot.state {
        AgentState::Error => ("Agent error".to_string(), SegmentTone::Error),
        AgentState::WaitingForInput => ("Agent needs input".to_string(), SegmentTone::Attention),
        AgentState::Generating => ("Agent generating".to_string(), SegmentTone::Active),
        AgentState::Idle if snapshot.unreviewed_buffers > 0 => (
            format!("Agent {} to review", snapshot.unreviewed_buffers),
            SegmentTone::Attention,
        ),
        AgentState::Idle => ("Agent".to_string(), SegmentTone::Dim),
    };

    let mut text = label;
    if let Some(model) = &snapshot.model {
        text.push_str(&format!(" · {model}"));
    }
    match (snapshot.used_tokens, snapshot.max_tokens) {
        (Some(used), Some(max)) => text.push_str(&format!(
            " · {}/{}",
            format_token_count(used),
            format_token_count(max)
        )),
        (Some(used), None) => text.push_str(&format!(" · {}", format_token_count(used))),
        _ => {}
    }

    StatuslineSegment::new(text, tone).tooltip("Toggle the agent panel")
}

struct AgentStatuslineSegment {
    panel: Option<Entity<AgentPanel>>,
    thread: Option<WeakEntity<AcpThread>>,
    panel_subscription: Option<Subscription>,
    thread_subscriptions: Vec<Subscription>,
    _workspace_subscription: Subscription,
}

impl AgentStatuslineSegment {
    fn new(
        workspace: Entity<Workspace>,
        panel: Option<Entity<AgentPanel>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_subscription = cx.subscribe(&workspace, |this, workspace, event, cx| {
            if let workspace::Event::PanelAdded(_) = event {
                let panel = workspace.read(cx).panel::<AgentPanel>(cx);
                this.bind_panel(panel, cx);
            }
        });
        let mut this = Self {
            panel: None,
            thread: None,
            panel_subscription: None,
            thread_subscriptions: Vec::new(),
            _workspace_subscription: workspace_subscription,
        };
        this.bind_panel(panel, cx);
        this
    }

    fn bind_panel(&mut self, panel: Option<Entity<AgentPanel>>, cx: &mut Context<Self>) {
        if self.panel == panel {
            return;
        }
        self.panel_subscription = panel.as_ref().map(|panel| {
            cx.observe(panel, |this, _, cx| {
                this.bind_thread(cx);
                cx.notify();
            })
        });
        self.panel = panel;
        self.bind_thread(cx);
        cx.notify();
    }

    fn bind_thread(&mut self, cx: &mut Context<Self>) {
        let thread = self
            .panel
            .as_ref()
            .and_then(|panel| panel.read(cx).active_agent_thread(cx));
        if self.thread.as_ref().and_then(WeakEntity::upgrade) == thread {
            return;
        }
        self.thread_subscriptions.clear();
        self.thread = thread.as_ref().map(Entity::downgrade);
        if let Some(thread) = thread {
            let action_log = thread.read(cx).action_log().clone();
            self.thread_subscriptions.push(cx.subscribe(
                &thread,
                |_, _, _, cx| cx.notify(),
            ));
            self.thread_subscriptions
                .push(cx.observe(&action_log, |_, _, cx| cx.notify()));
        }
        if let Some(thread_view) = self
            .panel
            .as_ref()
            .and_then(|panel| panel.read(cx).active_thread_view(cx))
        {
            self.thread_subscriptions
                .push(cx.observe(&thread_view, |_, _, cx| cx.notify()));
        }
    }

    fn snapshot(&self, cx: &App) -> Option<AgentSnapshot> {
        let panel = self.panel.as_ref()?.read(cx);
        let thread = panel.active_agent_thread(cx)?;
        let thread_view = panel.active_thread_view(cx);
        let thread = thread.read(cx);

        let state = if thread_view
            .as_ref()
            .is_some_and(|thread_view| thread_view.read(cx).has_thread_error())
        {
            AgentState::Error
        } else if thread.is_waiting_for_confirmation() {
            AgentState::WaitingForInput
        } else if thread.status() == ThreadStatus::Generating {
            AgentState::Generating
        } else {
            AgentState::Idle
        };

        let model = thread_view.as_ref().and_then(|thread_view| {
            let selector = thread_view.read(cx).model_selector.as_ref()?;
            Some(selector.read(cx).active_model(cx)?.name.clone())
        });
        let token_usage = thread.token_usage();

        Some(AgentSnapshot {
            state,
            model,
            used_tokens: token_usage.and_then(|usage| usage.used_tokens),
            max_tokens: token_usage.and_then(|usage| usage.max_tokens),
            unreviewed_buffers: thread.action_log().read(cx).changed_buffers(cx).count(),
        })
    }

    fn segment(&self, cx: &App) -> Option<StatuslineSegment> {
        if DisableAiSettings::get_global(cx).disable_ai {
            return None;
        }
        let snapshot = self.snapshot(cx)?;
        Some(describe(&snapshot).on_click(|window, cx| {
            window.dispatch_action(Box::new(ToggleFocus), cx);
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(state: AgentState) -> AgentSnapshot {
        AgentSnapshot {
            state,
            model: None,
            used_tokens: None,
            max_tokens: None,
            unreviewed_buffers: 0,
        }
    }

    #[test]
    fn test_describe_each_state() {
        let idle = describe(&snapshot(AgentState::Idle));
        assert_eq!((idle.text.as_ref(), idle.tone), ("Agent", SegmentTone::Dim));

        let generating = describe(&snapshot(AgentState::Generating));
        assert_eq!(
            (generating.text.as_ref(), generating.tone),
            ("Agent generating", SegmentTone::Active)
        );

        let waiting = describe(&snapshot(AgentState::WaitingForInput));
        assert_eq!(
            (waiting.text.as_ref(), waiting.tone),
            ("Agent needs input", SegmentTone::Attention)
        );

        let error = describe(&snapshot(AgentState::Error));
        assert_eq!(
            (error.text.as_ref(), error.tone),
            ("Agent error", SegmentTone::Error)
        );

        let unreviewed = describe(&AgentSnapshot {
            unreviewed_buffers: 3,
            ..snapshot(AgentState::Idle)
        });
        assert_eq!(
            (unreviewed.text.as_ref(), unreviewed.tone),
            ("Agent 3 to review", SegmentTone::Attention)
        );
    }

    #[test]
    fn test_describe_model_and_context_usage() {
        let described = describe(&AgentSnapshot {
            model: Some("Claude Sonnet".into()),
            used_tokens: Some(12_345),
            max_tokens: Some(200_000),
            ..snapshot(AgentState::Generating)
        });
        assert_eq!(
            described.text.as_ref(),
            "Agent generating · Claude Sonnet · 12k/200k"
        );

        let without_limit = describe(&AgentSnapshot {
            used_tokens: Some(900),
            ..snapshot(AgentState::Idle)
        });
        assert_eq!(without_limit.text.as_ref(), "Agent · 900");
        assert_eq!(format_token_count(1_500_000), "1.5M");
    }
}
