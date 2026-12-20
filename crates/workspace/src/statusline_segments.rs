use std::rc::Rc;

use gpui::{App, Context, Entity, Global, SharedString, Subscription, Window};

use crate::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentTone {
    Dim,
    Normal,
    Active,
    Attention,
    Error,
}

#[derive(Clone)]
pub struct StatuslineSegment {
    pub text: SharedString,
    pub tone: SegmentTone,
    pub tooltip: Option<SharedString>,
    pub on_click: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
}

impl StatuslineSegment {
    pub fn new(text: impl Into<SharedString>, tone: SegmentTone) -> Self {
        Self {
            text: text.into(),
            tone,
            tooltip: None,
            on_click: None,
        }
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    pub fn on_click(mut self, on_click: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(on_click));
        self
    }
}

/// A type-erased entity that can describe itself as a statusline segment.
pub struct StatuslineSegmentHandle {
    read: Box<dyn Fn(&App) -> Option<StatuslineSegment>>,
    observe: Box<dyn Fn(Box<dyn Fn(&mut App)>, &mut App) -> Subscription>,
}

impl StatuslineSegmentHandle {
    pub fn new<T: 'static>(
        entity: Entity<T>,
        read: fn(&T, &App) -> Option<StatuslineSegment>,
    ) -> Self {
        let read_entity = entity.clone();
        Self {
            read: Box::new(move |cx| read(read_entity.read(cx), cx)),
            observe: Box::new(move |on_change, cx| {
                cx.observe(&entity, move |_, cx| on_change(cx))
            }),
        }
    }

    pub fn segment(&self, cx: &App) -> Option<StatuslineSegment> {
        (self.read)(cx)
    }

    pub fn observe(&self, on_change: impl Fn(&mut App) + 'static, cx: &mut App) -> Subscription {
        (self.observe)(Box::new(on_change), cx)
    }
}

type SegmentFactory =
    Rc<dyn Fn(&Workspace, &mut Window, &mut Context<Workspace>) -> Option<StatuslineSegmentHandle>>;

#[derive(Default)]
struct StatuslineSegmentRegistry {
    factories: Vec<SegmentFactory>,
}

impl Global for StatuslineSegmentRegistry {}

/// Lets crates that the statusline cannot depend on contribute a segment to it.
/// The factory runs once per workspace, when its statusline is built.
pub fn register_statusline_segment(
    factory: impl Fn(&Workspace, &mut Window, &mut Context<Workspace>) -> Option<StatuslineSegmentHandle>
    + 'static,
    cx: &mut App,
) {
    cx.default_global::<StatuslineSegmentRegistry>()
        .factories
        .push(Rc::new(factory));
}

pub fn build_statusline_segments(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Vec<StatuslineSegmentHandle> {
    let factories = cx.default_global::<StatuslineSegmentRegistry>().factories.clone();
    factories
        .iter()
        .filter_map(|factory| factory(workspace, window, cx))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};

    use fs::FakeFs;
    use project::Project;
    use settings::SettingsStore;

    struct TestSegment {
        text: &'static str,
    }

    #[gpui::test]
    async fn test_registered_segments_are_built_per_workspace(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            register_statusline_segment(
                |_, _, cx| {
                    let source = cx.new(|_| TestSegment { text: "first" });
                    Some(StatuslineSegmentHandle::new(source, |source, _| {
                        Some(StatuslineSegment::new(source.text, SegmentTone::Active))
                    }))
                },
                cx,
            );
            register_statusline_segment(|_, _, _| None, cx);
            register_statusline_segment(
                |_, _, cx| {
                    let source = cx.new(|_| TestSegment { text: "second" });
                    Some(StatuslineSegmentHandle::new(source, |source, _| {
                        Some(StatuslineSegment::new(source.text, SegmentTone::Dim))
                    }))
                },
                cx,
            );
        });

        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let handles = workspace.update_in(cx, |workspace, window, cx| {
            build_statusline_segments(workspace, window, cx)
        });

        let segments: Vec<_> = cx.update(|_, cx| {
            handles
                .iter()
                .filter_map(|handle| handle.segment(cx))
                .map(|segment| (segment.text.to_string(), segment.tone))
                .collect()
        });
        assert_eq!(
            segments,
            vec![
                ("first".to_string(), SegmentTone::Active),
                ("second".to_string(), SegmentTone::Dim)
            ]
        );
    }
}
