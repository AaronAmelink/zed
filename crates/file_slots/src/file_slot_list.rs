use std::path::Path;

use file_icons::FileIcons;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Subscription,
    Task, WeakEntity, Window,
};
use menu::{Cancel, Confirm, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use open_path_prompt::file_finder_settings::FileFinderSettings;
use project::Project;
use settings::Settings as _;
use ui::{KeyBinding, ListItem, ListItemSpacing, Tooltip, prelude::*};
use workspace::{ModalView, Workspace, notifications::NotifyTaskExt as _};

use crate::{
    MoveSlotDown, MoveSlotUp, OpenSlot, PinFile, RemoveSlot, file_name, open_slot, show_toast,
    slot_store::{FileSlots, ProjectKey},
};

pub(crate) struct FileSlotList {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    slots: Entity<FileSlots>,
    project_key: ProjectKey,
    pub(crate) selected: usize,
    focus_handle: FocusHandle,
    _slots_changed: Subscription,
}

impl FileSlotList {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        slots: Entity<FileSlots>,
        project_key: ProjectKey,
        selected: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        let _slots_changed = cx.observe(&slots, |this, _, cx| {
            this.selected = this.selected.min(this.slot_count(cx).saturating_sub(1));
            cx.notify();
        });
        Self {
            workspace,
            project,
            slots,
            project_key,
            selected,
            focus_handle: cx.focus_handle(),
            _slots_changed,
        }
    }

    fn slot_count(&self, cx: &App) -> usize {
        self.slots.read(cx).paths(&self.project_key).len()
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index;
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        let next = (self.selected + 1) % self.slot_count(cx).max(1);
        self.select(next, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        let count = self.slot_count(cx).max(1);
        self.select((self.selected + count - 1) % count, cx);
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select(0, cx);
    }

    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.slot_count(cx).saturating_sub(1), cx);
    }

    fn open(&mut self, number: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                if let Some(message) = open_slot(workspace, number, window, cx) {
                    show_toast(workspace, message, cx);
                }
            });
        }
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected < self.slot_count(cx) {
            self.open(self.selected + 1, window, cx);
        }
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn remove(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self
            .slots
            .update(cx, |slots, cx| slots.remove(&self.project_key, index, cx));
        self.report(saved, window, cx);
    }

    fn move_selected_to(&mut self, target: usize, window: &mut Window, cx: &mut Context<Self>) {
        if target >= self.slot_count(cx) {
            return;
        }
        let saved = self.slots.update(cx, |slots, cx| {
            slots.swap(&self.project_key, self.selected, target, cx)
        });
        self.select(target, cx);
        self.report(saved, window, cx);
    }

    fn report(&self, saved: Task<anyhow::Result<()>>, window: &mut Window, cx: &mut App) {
        saved.detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    /// The folder relative to the worktree that holds the file, or in full outside the project.
    fn folder(&self, path: &str, cx: &App) -> String {
        let project = self.project.read(cx);
        let path_style = project.path_style(cx);
        let path = Path::new(path);
        let relative_path = project.visible_worktrees(cx).find_map(|worktree| {
            path_style
                .strip_prefix(path, worktree.read(cx).abs_path())
                .ok()
        });
        path_style
            .parent(relative_path.unwrap_or(path))
            .map(|folder| folder.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn render_row(&self, index: usize, path: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let name = file_name(path, self.project.read(cx).path_style(cx));
        let icon = FileFinderSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(Path::new(&name), cx))
            .flatten()
            .map(|icon| Icon::from_path(icon).color(Color::Muted));
        let remove_button = IconButton::new(("remove-slot", index), IconName::Close)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("Remove"))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.remove(index, window, cx);
            }));
        ListItem::new(index)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(index == self.selected)
            .start_slot(
                h_flex()
                    .gap_2()
                    .child(Label::new((index + 1).to_string()).color(Color::Muted))
                    .children(icon),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(Label::new(name))
                    .child(
                        Label::new(self.folder(path, cx))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .end_slot(remove_button)
            .show_end_slot_on_hover()
            .on_click(cx.listener(move |this, _, window, cx| this.open(index + 1, window, cx)))
    }

    fn render_hint(
        &self,
        actions: &[&dyn gpui::Action],
        label: &'static str,
        cx: &App,
    ) -> impl IntoElement {
        h_flex()
            .gap_1()
            .children(
                actions
                    .iter()
                    .map(|action| KeyBinding::for_action_in(*action, &self.focus_handle, cx)),
            )
            .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
    }
}

impl EventEmitter<DismissEvent> for FileSlotList {}

impl Focusable for FileSlotList {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for FileSlotList {}

impl Render for FileSlotList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let paths = self.slots.read(cx).paths(&self.project_key).to_vec();
        let rows = paths
            .iter()
            .enumerate()
            .map(|(index, path)| self.render_row(index, path, cx).into_any_element())
            .collect::<Vec<_>>();
        v_flex()
            .key_context("FileSlotList")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(34.))
            .py_1()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(
                cx.listener(|this, action: &OpenSlot, window, cx| this.open(action.0, window, cx)),
            )
            .on_action(cx.listener(|this, _: &RemoveSlot, window, cx| {
                this.remove(this.selected, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveSlotUp, window, cx| {
                if let Some(target) = this.selected.checked_sub(1) {
                    this.move_selected_to(target, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &MoveSlotDown, window, cx| {
                this.move_selected_to(this.selected + 1, window, cx)
            }))
            .when(rows.is_empty(), |this| {
                this.child(
                    h_flex()
                        .px_3()
                        .py_1()
                        .justify_between()
                        .child(Label::new("No files pinned").color(Color::Muted))
                        .child(KeyBinding::for_action(&PinFile, cx)),
                )
            })
            .children(rows)
            .child(
                h_flex()
                    .mt_1()
                    .px_3()
                    .pt_1()
                    .gap_3()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.render_hint(&[&Confirm], "open", cx))
                    .child(self.render_hint(&[&RemoveSlot], "remove", cx))
                    .child(self.render_hint(&[&MoveSlotUp, &MoveSlotDown], "move", cx)),
            )
    }
}
