//! Lists what saving would do to the disk and asks whether to do it, or lists why it can't.

use std::ops::Range;

use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, EventEmitter, FocusHandle, Focusable,
    ListSizingBehavior, Render, ScrollStrategy, SharedString, UniformListScrollHandle, WeakEntity,
    Window, uniform_list,
};
use ui::{KeyBinding, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::plan::{Change, Problem};

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub icon: Option<IconName>,
    pub text: SharedString,
    pub is_destructive: bool,
}

pub struct FolderChangeReview {
    headline: SharedString,
    rows: Vec<Row>,
    selected: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    can_apply: bool,
    sender: Option<oneshot::Sender<()>>,
}

impl FolderChangeReview {
    /// Returns whether the changes are to be applied.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        changes: &[(Change, String)],
        cx: &mut AsyncWindowContext,
    ) -> bool {
        let count = changes.len();
        let noun = if count == 1 { "change" } else { "changes" };
        let headline = format!("Apply {count} {noun}?").into();
        let rows = change_rows(changes);
        let (sender, receiver) = oneshot::channel();
        Self::open(workspace, headline, rows, Some(sender), cx) && receiver.await.is_ok()
    }

    pub fn show_problems(
        workspace: &WeakEntity<Workspace>,
        problems: &[Problem],
        cx: &mut AsyncWindowContext,
    ) {
        let headline = format!("{} problems, nothing was applied", problems.len()).into();
        let rows = problems
            .iter()
            .map(|problem| Row {
                icon: Some(IconName::Warning),
                text: problem.to_string().into(),
                is_destructive: false,
            })
            .collect();
        Self::open(workspace, headline, rows, None, cx);
    }

    fn open(
        workspace: &WeakEntity<Workspace>,
        headline: SharedString,
        rows: Vec<Row>,
        sender: Option<oneshot::Sender<()>>,
        cx: &mut AsyncWindowContext,
    ) -> bool {
        let opened = workspace.update_in(cx, |workspace, window, cx| {
            // Opening a modal of the type that is already open would only close that one.
            if workspace.active_modal::<Self>(cx).is_some() {
                return false;
            }
            workspace.toggle_modal(window, cx, |_, cx| Self {
                headline,
                rows,
                selected: 0,
                scroll_handle: UniformListScrollHandle::new(),
                focus_handle: cx.focus_handle(),
                can_apply: sender.is_some(),
                sender,
            });
            workspace.active_modal::<Self>(cx).is_some()
        });
        opened.log_err().unwrap_or(false)
    }

    #[cfg(test)]
    pub fn headline(&self) -> &str {
        &self.headline
    }

    #[cfg(test)]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    #[cfg(test)]
    pub fn selected(&self) -> usize {
        self.selected
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(sender) = self.sender.take()
            && sender.send(()).is_err()
        {
            log::debug!("the folder editor was closed before its changes were applied");
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(self.selected.saturating_sub(1), cx);
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(
            (self.selected + 1).min(self.rows.len().saturating_sub(1)),
            cx,
        );
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index;
        self.scroll_handle
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        range
            .filter_map(|index| {
                let row = self.rows.get(index)?;
                let color = if row.is_destructive {
                    Color::Error
                } else {
                    Color::Default
                };
                Some(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .px_1()
                        .when(index == self.selected, |this| {
                            this.bg(cx.theme().colors().element_selected)
                        })
                        .children(
                            row.icon
                                .map(|icon| Icon::new(icon).size(IconSize::Small).color(color)),
                        )
                        .child(Label::new(row.text.clone()).color(color).single_line())
                        .into_any_element(),
                )
            })
            .collect()
    }
}

/// What goes to the trash comes first, in a group of its own.
fn change_rows(changes: &[(Change, String)]) -> Vec<Row> {
    let (trashed, others): (Vec<_>, Vec<_>) = changes
        .iter()
        .partition(|(change, _)| matches!(change, Change::Trash { .. }));
    let row = |(change, description): &(Change, String)| {
        let icon = match change {
            Change::CreateFolder { .. } => IconName::Folder,
            Change::CreateFile { .. } => IconName::Plus,
            Change::Copy { .. } => IconName::Copy,
            Change::Move { .. } => IconName::ArrowRight,
            Change::Trash { .. } => IconName::Trash,
        };
        Row {
            icon: Some(icon),
            text: description.clone().into(),
            is_destructive: matches!(change, Change::Trash { .. }),
        }
    };
    let header = |text: String, is_destructive| Row {
        icon: None,
        text: text.into(),
        is_destructive,
    };

    let mut rows = Vec::with_capacity(changes.len() + 2);
    if !trashed.is_empty() {
        rows.push(header(format!("Move to trash ({})", trashed.len()), true));
        rows.extend(trashed.iter().map(|change| row(change)));
        if !others.is_empty() {
            rows.push(header(format!("Other changes ({})", others.len()), false));
        }
    }
    rows.extend(others.iter().map(|change| row(change)));
    rows
}

impl EventEmitter<DismissEvent> for FolderChangeReview {}

impl Focusable for FolderChangeReview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for FolderChangeReview {}

impl Render for FolderChangeReview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("FolderChangeReview")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(48.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_next))
            .child(Label::new(self.headline.clone()))
            .child(
                uniform_list(
                    "folder-changes",
                    self.rows.len(),
                    cx.processor(|this, range, _, cx| this.render_rows(range, cx)),
                )
                .with_sizing_behavior(ListSizingBehavior::Infer)
                .track_scroll(&self.scroll_handle)
                .max_h(rems(24.))
                .font_buffer(cx),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("keep-folder-changes", "Back")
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
                    .when(self.can_apply, |this| {
                        this.child(
                            Button::new("apply-folder-changes", "Apply")
                                .label_size(LabelSize::Small)
                                .key_binding(KeyBinding::for_action_in(
                                    &menu::Confirm,
                                    &self.focus_handle,
                                    cx,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm(&menu::Confirm, window, cx);
                                })),
                        )
                    }),
            )
    }
}
