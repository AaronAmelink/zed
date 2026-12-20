use action_log::ActionLog;
use gpui::{App, AppContext as _, Context, Entity, Global, Subscription, WeakEntity};
use project::{ProjectItem as _, ProjectPath};
use workspace::Workspace;

struct TrackedActionLog {
    workspace: WeakEntity<Workspace>,
    action_log: WeakEntity<ActionLog>,
    _subscription: Subscription,
}

/// Feeds the workspace's tab indicators: a tab is marked while the agent's
/// action log holds unreviewed edits for its buffer.
#[derive(Default)]
pub(crate) struct PendingEditMarker {
    tracked: Vec<TrackedActionLog>,
}

struct PendingEditMarkerGlobal(Entity<PendingEditMarker>);

impl Global for PendingEditMarkerGlobal {}

impl PendingEditMarker {
    fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<PendingEditMarkerGlobal>() {
            return global.0.clone();
        }
        let entity = cx.new(|_| Self::default());
        cx.set_global(PendingEditMarkerGlobal(entity.clone()));
        let provider_entity = entity.clone();
        workspace::pending_edits::set_pending_edits_provider(
            move |project_path, cx| provider_entity.read(cx).has_pending_edits(project_path, cx),
            cx,
        );
        entity
    }

    pub(crate) fn track(
        workspace: &WeakEntity<Workspace>,
        action_log: &Entity<ActionLog>,
        cx: &mut App,
    ) {
        Self::global(cx).update(cx, |this, cx| {
            this.tracked
                .retain(|tracked| tracked.workspace != *workspace && tracked.workspace.upgrade().is_some());
            let subscription = cx.observe(action_log, {
                let workspace = workspace.clone();
                move |_, _, cx| Self::notify_workspace(&workspace, cx)
            });
            this.tracked.push(TrackedActionLog {
                workspace: workspace.clone(),
                action_log: action_log.downgrade(),
                _subscription: subscription,
            });
            Self::notify_workspace(workspace, cx);
        });
    }

    fn notify_workspace(workspace: &WeakEntity<Workspace>, cx: &mut Context<Self>) {
        let workspace = workspace.clone();
        cx.defer(move |cx| {
            workspace
                .update(cx, |workspace, cx| workspace.notify_pending_edits_changed(cx))
                .ok();
        });
    }

    fn has_pending_edits(&self, project_path: &ProjectPath, cx: &App) -> bool {
        self.tracked.iter().any(|tracked| {
            let Some(action_log) = tracked.action_log.upgrade() else {
                return false;
            };
            action_log
                .read(cx)
                .changed_buffers(cx)
                .any(|(buffer, _)| buffer.read(cx).project_path(cx).as_ref() == Some(project_path))
        })
    }
}
