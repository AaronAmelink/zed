use crate::{
    Workspace,
    item::ItemHandle,
    pane::render_item_indicator,
};
use gpui::{AnyElement, App, Context, Global, SharedString};
use project::ProjectPath;
use std::rc::Rc;
use ui::{Indicator, Tooltip, prelude::*};

const AGENT_PROVIDER_ID: &str = "agent";

/// How a tab is marked by a pending-edits provider.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingEditIndicator {
    pub color: Color,
    pub tooltip: SharedString,
}

type PendingEditsProvider = Rc<dyn Fn(&ProjectPath, &App) -> Option<PendingEditIndicator>>;

#[derive(Default)]
struct GlobalPendingEditsProviders(Vec<(&'static str, PendingEditsProvider)>);

impl Global for GlobalPendingEditsProviders {}

/// Lets a crate that workspace can't depend on mark tabs with an indicator.
/// Providers are asked in registration order and the first indicator wins.
/// Registering an `id` again replaces its provider. Call
/// [`Workspace::notify_pending_edits_changed`] whenever an answer changes.
pub fn register_pending_edits_provider(
    id: &'static str,
    provider: impl Fn(&ProjectPath, &App) -> Option<PendingEditIndicator> + 'static,
    cx: &mut App,
) {
    let providers = cx.default_global::<GlobalPendingEditsProviders>();
    let provider: PendingEditsProvider = Rc::new(provider);
    match providers
        .0
        .iter_mut()
        .find(|(existing_id, _)| *existing_id == id)
    {
        Some(existing) => existing.1 = provider,
        None => providers.0.push((id, provider)),
    }
}

pub fn unregister_pending_edits_provider(id: &'static str, cx: &mut App) {
    if cx.has_global::<GlobalPendingEditsProviders>() {
        cx.global_mut::<GlobalPendingEditsProviders>()
            .0
            .retain(|(existing_id, _)| *existing_id != id);
    }
}

/// Registers the provider for unreviewed agent edits.
pub fn set_pending_edits_provider(
    provider: impl Fn(&ProjectPath, &App) -> bool + 'static,
    cx: &mut App,
) {
    register_pending_edits_provider(
        AGENT_PROVIDER_ID,
        move |project_path, cx| {
            provider(project_path, cx).then(|| PendingEditIndicator {
                color: Color::Created,
                tooltip: "Unreviewed agent edits".into(),
            })
        },
        cx,
    );
}

pub fn clear_pending_edits_provider(cx: &mut App) {
    unregister_pending_edits_provider(AGENT_PROVIDER_ID, cx);
}

fn item_pending_indicator(item: &dyn ItemHandle, cx: &App) -> Option<PendingEditIndicator> {
    let providers = cx.try_global::<GlobalPendingEditsProviders>()?;
    let project_paths = item.project_paths(cx);
    providers.0.iter().find_map(|(_, provider)| {
        project_paths
            .iter()
            .find_map(|project_path| provider(project_path, cx))
    })
}

#[cfg(test)]
pub(crate) fn item_has_pending_edits(item: &dyn ItemHandle, cx: &App) -> bool {
    item_pending_indicator(item, cx).is_some()
}

/// The start-slot marker for a tab: conflicts win, then provider indicators
/// such as unreviewed agent edits, then the usual dirty dot.
pub fn render_tab_indicator(item: Box<dyn ItemHandle>, cx: &App) -> Option<AnyElement> {
    if !item.has_conflict(cx)
        && let Some(indicator) = item_pending_indicator(item.as_ref(), cx)
    {
        return Some(
            div()
                .id("pending-edits-indicator")
                .child(Indicator::dot().color(indicator.color))
                .tooltip(Tooltip::text(indicator.tooltip))
                .into_any_element(),
        );
    }
    render_item_indicator(item, cx).map(IntoElement::into_any_element)
}

impl Workspace {
    pub fn notify_pending_edits_changed(&mut self, cx: &mut Context<Self>) {
        for pane in self.panes().to_vec() {
            pane.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::test::{TestItem, TestProjectItem},
        tests::init_test,
    };
    use fs::FakeFs;
    use gpui::{Entity, TestAppContext};
    use project::Project;
    use serde_json::json;

    #[gpui::test]
    async fn test_pending_edits_provider_marks_and_clears_tabs(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "1.txt": "", "2.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        let marked = Rc::new(std::cell::RefCell::new(None::<String>));
        let first = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        let second = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(2, "2.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(first.clone()), None, true, window, cx);
            workspace.add_item_to_active_pane(Box::new(second.clone()), None, true, window, cx);
        });

        cx.update(|_, cx| {
            let marked = marked.clone();
            set_pending_edits_provider(
                move |project_path, _| {
                    marked.borrow().as_deref() == Some(project_path.path.as_unix_str())
                },
                cx,
            );
        });
        let has_marker = |item: &Entity<TestItem>, cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| item_has_pending_edits(item, cx))
        };

        assert!(!has_marker(&first, cx));
        assert!(!has_marker(&second, cx));

        *marked.borrow_mut() = Some("1.txt".to_string());
        workspace.update(cx, |workspace, cx| workspace.notify_pending_edits_changed(cx));
        assert!(has_marker(&first, cx));
        assert!(!has_marker(&second, cx));
        let rendered = cx.update(|_, cx| render_tab_indicator(Box::new(first.clone()), cx));
        assert!(rendered.is_some());

        *marked.borrow_mut() = None;
        workspace.update(cx, |workspace, cx| workspace.notify_pending_edits_changed(cx));
        assert!(!has_marker(&first, cx));
        let rendered = cx.update(|_, cx| render_tab_indicator(Box::new(first.clone()), cx));
        assert!(rendered.is_none());

        cx.update(|_, cx| clear_pending_edits_provider(cx));
    }

    #[gpui::test]
    async fn test_first_registered_provider_wins_and_replacing_keeps_order(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "1.txt": "" })).await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let item = cx.new(|cx| {
            TestItem::new(cx).with_project_items(&[TestProjectItem::new(1, "1.txt", cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        });

        let tooltip_of = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                item_pending_indicator(&item, cx).map(|indicator| indicator.tooltip.to_string())
            })
        };
        assert_eq!(tooltip_of(cx), None);

        cx.update(|_, cx| {
            register_pending_edits_provider(
                "first",
                |_, _| {
                    Some(PendingEditIndicator {
                        color: Color::Warning,
                        tooltip: "first".into(),
                    })
                },
                cx,
            );
            register_pending_edits_provider(
                "second",
                |_, _| {
                    Some(PendingEditIndicator {
                        color: Color::Created,
                        tooltip: "second".into(),
                    })
                },
                cx,
            );
        });
        assert_eq!(tooltip_of(cx).as_deref(), Some("first"));

        cx.update(|_, cx| {
            register_pending_edits_provider("first", |_, _| None, cx);
        });
        assert_eq!(tooltip_of(cx).as_deref(), Some("second"));

        cx.update(|_, cx| {
            unregister_pending_edits_provider("first", cx);
            unregister_pending_edits_provider("second", cx);
        });
        assert_eq!(tooltip_of(cx), None);
    }
}