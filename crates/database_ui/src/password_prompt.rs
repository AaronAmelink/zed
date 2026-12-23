use anyhow::Result;
use editor::Editor;
use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Render, SharedString, WeakEntity, Window,
};
use ui::prelude::*;
use workspace::{ModalView, Workspace};

pub struct PasswordPrompt {
    editor: Entity<Editor>,
    pub(crate) title: SharedString,
    previous_error: Option<SharedString>,
    sender: Option<oneshot::Sender<String>>,
}

impl PasswordPrompt {
    /// Asks for a password. Returns `None` if the prompt is dismissed.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        title: SharedString,
        previous_error: Option<SharedString>,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<String>> {
        let (sender, receiver) = oneshot::channel();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_masked(true, cx);
                    editor
                });
                Self {
                    editor,
                    title,
                    previous_error,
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
        let password = self.editor.read(cx).text(cx);
        if let Some(sender) = self.sender.take()
            && sender.send(password).is_err()
        {
            log::debug!("the connection attempt ended before a password was entered");
        }
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for PasswordPrompt {}

impl Focusable for PasswordPrompt {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ModalView for PasswordPrompt {}

impl Render for PasswordPrompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabasePasswordPrompt")
            .elevation_3(cx)
            .w(rems(28.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .child(Label::new(self.title.clone()))
            .child(self.editor.clone())
            .when_some(self.previous_error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
    }
}
