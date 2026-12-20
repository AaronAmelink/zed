use editor::Editor;
use gpui::{App, AppContext as _, Context, Entity, Subscription, WeakEntity};
use language::language_settings::{EditPredictionProvider, all_language_settings};
use project::DisableAiSettings;
use settings::{Settings, SettingsStore};
use workspace::{
    Workspace,
    statusline_segments::{
        SegmentTone, StatuslineSegment, StatuslineSegmentHandle, register_statusline_segment,
    },
};

use crate::ToggleMenu;

pub(crate) fn init(cx: &mut App) {
    register_statusline_segment(
        |workspace, _, cx| {
            let workspace_handle = cx.entity();
            let editor = workspace.active_item_as::<Editor>(cx);
            let segment = cx.new(|cx| PredictionStatuslineSegment::new(workspace_handle, editor, cx));
            Some(StatuslineSegmentHandle::new(segment, |segment, cx| {
                segment.segment(cx)
            }))
        },
        cx,
    );
}

fn provider_name(provider: EditPredictionProvider) -> Option<&'static str> {
    match provider {
        EditPredictionProvider::None => None,
        EditPredictionProvider::Copilot => Some("Copilot"),
        EditPredictionProvider::Zed => Some("Zed"),
        EditPredictionProvider::Codestral => Some("Codestral"),
        EditPredictionProvider::Ollama => Some("Ollama"),
        EditPredictionProvider::OpenAiCompatibleApi => Some("OpenAI-compatible"),
        EditPredictionProvider::Mercury => Some("Mercury"),
    }
}

fn describe(provider: EditPredictionProvider, enabled_for_buffer: bool) -> StatuslineSegment {
    let Some(name) = provider_name(provider) else {
        return StatuslineSegment::new("Predict off", SegmentTone::Dim)
            .tooltip("Edit predictions are disabled");
    };
    if enabled_for_buffer {
        StatuslineSegment::new(format!("Predict {name}"), SegmentTone::Normal)
            .tooltip("Edit predictions are enabled for this buffer")
    } else {
        StatuslineSegment::new(format!("Predict {name} off"), SegmentTone::Dim)
            .tooltip("Edit predictions are disabled for this buffer")
    }
}

struct PredictionStatuslineSegment {
    editor: Option<WeakEntity<Editor>>,
    editor_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl PredictionStatuslineSegment {
    fn new(
        workspace: Entity<Workspace>,
        editor: Option<Entity<Editor>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.subscribe(&workspace, |this, workspace, event, cx| {
                if let workspace::Event::ActiveItemChanged = event {
                    let editor = workspace.read(cx).active_item_as::<Editor>(cx);
                    this.bind_editor(editor, cx);
                }
            }),
            cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
        ];
        let mut this = Self {
            editor: None,
            editor_subscription: None,
            _subscriptions: subscriptions,
        };
        this.bind_editor(editor, cx);
        this
    }

    fn bind_editor(&mut self, editor: Option<Entity<Editor>>, cx: &mut Context<Self>) {
        self.editor_subscription = editor
            .as_ref()
            .map(|editor| cx.observe(editor, |_, _, cx| cx.notify()));
        self.editor = editor.as_ref().map(Entity::downgrade);
        cx.notify();
    }

    fn segment(&self, cx: &App) -> Option<StatuslineSegment> {
        if DisableAiSettings::get_global(cx).disable_ai {
            return None;
        }
        let editor = self.editor.as_ref()?.upgrade()?.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let anchor = editor.selections.newest_anchor().start;
        let enabled_for_file = snapshot.file_at(anchor).is_none_or(|file| {
            all_language_settings(Some(file), cx).edit_predictions_enabled_for_file(file, cx)
        });
        let provider = all_language_settings(None, cx).edit_predictions.provider;
        Some(
            describe(provider, enabled_for_file && editor.edit_predictions_enabled())
                .on_click(|window, cx| window.dispatch_action(Box::new(ToggleMenu), cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_describe_provider_and_buffer_state() {
        let enabled = describe(EditPredictionProvider::Copilot, true);
        assert_eq!(
            (enabled.text.as_ref(), enabled.tone),
            ("Predict Copilot", SegmentTone::Normal)
        );

        let disabled_for_buffer = describe(EditPredictionProvider::Zed, false);
        assert_eq!(
            (disabled_for_buffer.text.as_ref(), disabled_for_buffer.tone),
            ("Predict Zed off", SegmentTone::Dim)
        );

        let no_provider = describe(EditPredictionProvider::None, true);
        assert_eq!(
            (no_provider.text.as_ref(), no_provider.tone),
            ("Predict off", SegmentTone::Dim)
        );
    }
}
