use crate::Workspace;
use gpui::{App, Global};
use std::rc::Rc;

type ClaudeCodeProbe = Rc<dyn Fn(&Workspace, &App) -> bool>;

struct GlobalClaudeCodeProbe(ClaudeCodeProbe);

impl Global for GlobalClaudeCodeProbe {}

/// Lets a crate that workspace can't depend on (the terminal view) say whether
/// a Claude Code terminal exists in a workspace, so callers that can't see
/// terminals (vim) can pick between sending to it and sending to the agent.
pub fn set_claude_code_probe(probe: impl Fn(&Workspace, &App) -> bool + 'static, cx: &mut App) {
    cx.set_global(GlobalClaudeCodeProbe(Rc::new(probe)));
}

impl Workspace {
    pub fn has_claude_code_terminal(&self, cx: &App) -> bool {
        cx.try_global::<GlobalClaudeCodeProbe>()
            .is_some_and(|probe| (probe.0)(self, cx))
    }
}
