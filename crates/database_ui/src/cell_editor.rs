use anyhow::Result;
use editor::Editor;
use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Render, SharedString, WeakEntity, Window,
};
use language::language_settings::SoftWrap;
use ui::{KeyBinding, prelude::*};
use workspace::{ModalView, Workspace};

use crate::SaveNull;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellValue {
    Text(String),
    Null,
}

pub struct CellEditor {
    editor: Entity<Editor>,
    title: SharedString,
    initial_edit_count: usize,
    sender: Option<oneshot::Sender<CellValue>>,
}

impl CellEditor {
    /// Asks for the new value of a cell. Returns `None` if the prompt is dismissed, or if it is
    /// confirmed without an edit, as the text can't tell an empty value from a missing one.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        title: SharedString,
        text: String,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<CellValue>> {
        let (sender, receiver) = oneshot::channel();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::auto_height(1, 20, window, cx);
                    editor.set_use_modal_editing(true);
                    editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
                    editor.set_text(text, window, cx);
                    editor
                });
                let initial_edit_count = edit_count(&editor, cx);
                Self {
                    editor,
                    title,
                    initial_edit_count,
                    sender: Some(sender),
                }
            });
        })?;
        Ok(receiver.await.ok())
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if edit_count(&self.editor, cx) == self.initial_edit_count {
            cx.emit(DismissEvent);
            return;
        }
        let text = self.editor.read(cx).text(cx);
        self.submit(CellValue::Text(text), cx);
    }

    fn save_null(&mut self, _: &SaveNull, _: &mut Window, cx: &mut Context<Self>) {
        self.submit(CellValue::Null, cx);
    }

    fn submit(&mut self, value: CellValue, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take()
            && sender.send(value).is_err()
        {
            log::debug!("the results were closed before the cell was saved");
        }
        cx.emit(DismissEvent);
    }
}

fn edit_count(editor: &Entity<Editor>, cx: &App) -> usize {
    editor.read(cx).buffer().read(cx).snapshot(cx).edit_count()
}

impl EventEmitter<DismissEvent> for CellEditor {}

impl Focusable for CellEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ModalView for CellEditor {}

impl Render for CellEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.editor.focus_handle(cx);
        v_flex()
            .key_context("DatabaseCellEditor")
            .elevation_3(cx)
            .w(rems(36.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::save_null))
            .child(Label::new(self.title.clone()))
            .child(self.editor.clone())
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("save-null", "Set to NULL")
                            .label_size(LabelSize::Small)
                            .key_binding(KeyBinding::for_action_in(&SaveNull, &focus_handle, cx))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_null(&SaveNull, window, cx);
                            })),
                    )
                    .child(
                        Button::new("save-cell", "Save")
                            .label_size(LabelSize::Small)
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Confirm,
                                &focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(&menu::Confirm, window, cx);
                            })),
                    ),
            )
    }
}
