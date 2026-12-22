//! Shows the statements that saving would execute, and asks whether to run them.

use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, Hsla,
    Render, ScrollHandle, SharedString, WeakEntity, Window,
};
use ui::{KeyBinding, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

const SCROLL_LINES: f32 = 3.;

/// What makes a connection that guards its writes stand out in the review.
pub struct WriteWarning {
    pub connection: SharedString,
    pub color: Option<Hsla>,
}

pub struct ChangeReview {
    statements: Vec<SharedString>,
    warning: Option<WriteWarning>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    sender: Option<oneshot::Sender<()>>,
}

impl ChangeReview {
    /// Returns whether the statements are to be run.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        statements: Vec<String>,
        warning: Option<WriteWarning>,
        cx: &mut AsyncWindowContext,
    ) -> bool {
        let (sender, receiver) = oneshot::channel();
        let opened = workspace.update_in(cx, |workspace, window, cx| {
            // Opening a modal of the type that is already open would only close that one.
            if workspace.active_modal::<Self>(cx).is_some() {
                return;
            }
            workspace.toggle_modal(window, cx, |_, cx| Self {
                statements: statements.into_iter().map(SharedString::from).collect(),
                warning,
                scroll_handle: ScrollHandle::new(),
                focus_handle: cx.focus_handle(),
                sender: Some(sender),
            });
        });
        opened.log_err().is_some() && receiver.await.is_ok()
    }

    #[cfg(test)]
    pub fn statements(&self) -> &[SharedString] {
        &self.statements
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take()
            && sender.send(()).is_err()
        {
            log::debug!("the results were closed before their changes were applied");
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn scroll_up(&mut self, _: &menu::SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        self.scroll(window.line_height() * SCROLL_LINES, cx);
    }

    fn scroll_down(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.scroll(-window.line_height() * SCROLL_LINES, cx);
    }

    fn scroll(&mut self, distance: Pixels, cx: &mut Context<Self>) {
        let mut offset = self.scroll_handle.offset();
        offset.y = (offset.y + distance)
            .min(px(0.))
            .max(-self.scroll_handle.max_offset().y);
        self.scroll_handle.set_offset(offset);
        cx.notify();
    }
}

impl EventEmitter<DismissEvent> for ChangeReview {}

impl Focusable for ChangeReview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ChangeReview {}

impl Render for ChangeReview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.statements.len();
        let noun = if count == 1 {
            "statement"
        } else {
            "statements"
        };
        v_flex()
            .key_context("DatabaseChangeReview")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(48.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .when_some(self.warning.as_ref(), |this, warning| {
                this.child(
                    div()
                        .p_2()
                        .border_2()
                        .border_color(warning.color.unwrap_or(cx.theme().status().warning))
                        .child(
                            Headline::new(format!("Writing to {}", warning.connection))
                                .size(HeadlineSize::Medium),
                        ),
                )
            })
            .child(Label::new(format!("Apply {count} {noun}?")))
            .child(
                v_flex()
                    .id("change-statements")
                    .max_h(rems(24.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .font_buffer(cx)
                    .gap_1()
                    .children(
                        self.statements
                            .iter()
                            .map(|statement| div().child(statement.clone())),
                    ),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("keep-changes", "Back")
                            .label_size(LabelSize::Small)
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Cancel,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel(&menu::Cancel, window, cx);
                            })),
                    )
                    .child(
                        Button::new("apply-changes", "Apply")
                            .label_size(LabelSize::Small)
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Confirm,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(&menu::Confirm, window, cx);
                            })),
                    ),
            )
    }
}
