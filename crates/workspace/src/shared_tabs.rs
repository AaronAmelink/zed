use crate::{
    CloseSplit, Pane, SaveIntent, SplitDirection, TabBarSettings, Workspace,
    item::{ClosePosition, ItemHandle, ItemSettings, ShowCloseButton, TabContentParams},
    move_item,
    pane::tab_details,
    pending_edits::render_tab_indicator,
};
use collections::HashSet;
use gpui::{AnyElement, App, Context, Entity, EntityId, Focusable as _, Window};
use project::ProjectPath;
use settings::Settings as _;
use ui::{IconButtonShape, Tab, TabBar, TabPosition, prelude::*};
use util::ResultExt as _;

/// One entry in the shared tab bar. A file open in several splits is a single
/// entry; anything else (terminals, project search, ...) stays one entry per item.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(crate) enum SharedTabKey {
    File(ProjectPath),
    Item(EntityId),
}

impl SharedTabKey {
    fn for_item(item: &dyn ItemHandle, cx: &App) -> Self {
        match item.single_file_project_path(cx) {
            Some(project_path) => Self::File(project_path),
            None => Self::Item(item.item_id()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SharedTabTarget {
    Index(usize),
    Next { wrap_around: bool },
    Previous { wrap_around: bool },
    Last,
}

struct SharedTab {
    key: SharedTabKey,
    item: Box<dyn ItemHandle>,
    pane: Entity<Pane>,
}

impl Workspace {
    pub(crate) fn remember_shared_tab(&mut self, item: &dyn ItemHandle, cx: &App) {
        let key = SharedTabKey::for_item(item, cx);
        if !self.shared_tab_order.contains(&key) {
            self.shared_tab_order.push(key);
        }
    }

    pub(crate) fn forget_closed_shared_tabs(&mut self, cx: &App) {
        let open_keys = self
            .center
            .panes()
            .into_iter()
            .flat_map(|pane| pane.read(cx).items())
            .map(|item| SharedTabKey::for_item(item.as_ref(), cx))
            .collect::<HashSet<_>>();
        self.shared_tab_order.retain(|key| open_keys.contains(key));
    }

    /// Every tab of the center splits, in the order they were first opened. When
    /// an entry is open in several splits, the active split's item represents it.
    fn shared_tabs(&self, cx: &App) -> Vec<SharedTab> {
        let active_pane = self.active_pane();
        let mut tabs: Vec<SharedTab> = Vec::new();
        for pane in self.center.panes() {
            for item in pane.read(cx).items() {
                let key = SharedTabKey::for_item(item.as_ref(), cx);
                match tabs.iter_mut().find(|tab| tab.key == key) {
                    Some(tab) => {
                        if pane == active_pane {
                            tab.item = item.boxed_clone();
                            tab.pane = pane.clone();
                        }
                    }
                    None => tabs.push(SharedTab {
                        key,
                        item: item.boxed_clone(),
                        pane: pane.clone(),
                    }),
                }
            }
        }
        tabs.sort_by_key(|tab| {
            self.shared_tab_order
                .iter()
                .position(|key| *key == tab.key)
                .unwrap_or(usize::MAX)
        });
        tabs
    }

    fn active_shared_tab_index(&self, tabs: &[SharedTab], cx: &App) -> Option<usize> {
        let active_item = self.active_pane().read(cx).active_item()?;
        let active_key = SharedTabKey::for_item(active_item.as_ref(), cx);
        tabs.iter().position(|tab| tab.key == active_key)
    }

    pub(crate) fn activate_shared_tab(
        &mut self,
        target: SharedTabTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = self.shared_tabs(cx);
        let Some(last_index) = tabs.len().checked_sub(1) else {
            return;
        };
        let active_index = self.active_shared_tab_index(&tabs, cx);
        let index = match target {
            SharedTabTarget::Index(index) => index.min(last_index),
            SharedTabTarget::Last => last_index,
            SharedTabTarget::Next { wrap_around } => match active_index {
                Some(index) if index < last_index => index + 1,
                Some(index) if !wrap_around => index,
                _ => 0,
            },
            SharedTabTarget::Previous { wrap_around } => match active_index {
                Some(index) if index > 0 => index - 1,
                Some(index) if !wrap_around => index,
                _ => last_index,
            },
        };
        if let Some(tab) = tabs.into_iter().nth(index) {
            self.show_shared_tab(tab, window, cx);
        }
    }

    /// Shows the tab in the active split: a file gets its own editor there, like
    /// a Neovim buffer shown in another window; anything else is moved over.
    fn show_shared_tab(&mut self, tab: SharedTab, window: &mut Window, cx: &mut Context<Self>) {
        let active_pane = self.active_pane().clone();
        if tab.pane == active_pane {
            active_pane.update(cx, |pane, cx| {
                if let Some(index) = pane.index_for_item(tab.item.as_ref()) {
                    pane.activate_item(index, true, true, window, cx);
                }
            });
            return;
        }
        match tab.key {
            SharedTabKey::File(project_path) => {
                self.open_path(
                    project_path,
                    Some(active_pane.downgrade()),
                    true,
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
            }
            SharedTabKey::Item(item_id) => {
                let destination_index = active_pane.read(cx).items_len();
                move_item(
                    &tab.pane,
                    &active_pane,
                    item_id,
                    destination_index,
                    true,
                    window,
                    cx,
                );
            }
        }
    }

    fn close_shared_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.shared_tabs(cx).into_iter().nth(index) else {
            return;
        };
        match tab.key {
            SharedTabKey::File(project_path) => {
                self.close_items_with_project_path(
                    &project_path,
                    SaveIntent::Close,
                    false,
                    window,
                    cx,
                );
            }
            SharedTabKey::Item(item_id) => {
                tab.pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
                        .detach_and_log_err(cx);
                });
            }
        }
    }

    /// Closes the active split without closing its tabs: they move to a
    /// neighboring split, like Neovim keeping buffers when a window closes.
    pub(crate) fn close_split(
        &mut self,
        _: &CloseSplit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.active_pane().clone();
        let Some(neighbor) = [
            SplitDirection::Right,
            SplitDirection::Down,
            SplitDirection::Left,
            SplitDirection::Up,
        ]
        .into_iter()
        .find_map(|direction| self.find_pane_in_direction(direction, cx)) else {
            return;
        };

        let mut neighbor_keys = neighbor
            .read(cx)
            .items()
            .map(|item| SharedTabKey::for_item(item.as_ref(), cx))
            .collect::<HashSet<_>>();
        let items = pane
            .read(cx)
            .items()
            .map(|item| item.boxed_clone())
            .collect::<Vec<_>>();
        for item in items {
            if !neighbor_keys.insert(SharedTabKey::for_item(item.as_ref(), cx)) {
                continue;
            }
            pane.update(cx, |pane, cx| {
                pane.remove_item(item.item_id(), false, false, window, cx)
            });
            neighbor.update(cx, |neighbor, cx| {
                neighbor.add_item_inner(item, false, false, false, None, window, cx)
            });
        }

        self.remove_pane(pane, Some(neighbor.clone()), window, cx);
        window.focus(&neighbor.focus_handle(cx), cx);
    }

    pub(crate) fn render_shared_tab_bar(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let tab_bar_settings = TabBarSettings::get_global(cx);
        if !tab_bar_settings.shared || !tab_bar_settings.show {
            return None;
        }

        let tabs = self.shared_tabs(cx);
        let active_index = self.active_shared_tab_index(&tabs, cx);
        let items = tabs
            .iter()
            .map(|tab| tab.item.boxed_clone())
            .collect::<Vec<_>>();
        let details = tab_details(&items, window, cx);
        let last_index = tabs.len().saturating_sub(1);
        let item_settings = ItemSettings::get_global(cx);
        let close_side = match item_settings.close_position {
            ClosePosition::Left => ui::TabCloseSide::Start,
            ClosePosition::Right => ui::TabCloseSide::End,
        };
        let show_close_button = item_settings.show_close_button;
        let workspace = self.weak_handle();

        let tab_elements = tabs
            .into_iter()
            .zip(details)
            .enumerate()
            .map(|(index, (tab, detail))| {
                let is_active = active_index == Some(index);
                let label = tab.item.tab_content(
                    TabContentParams {
                        detail: Some(detail),
                        selected: is_active,
                        preview: false,
                        deemphasized: false,
                        max_title_len: None,
                        truncate_title_middle: false,
                    },
                    window,
                    cx,
                );
                let icon = tab
                    .item
                    .tab_icon(window, cx)
                    .map(|icon| icon.size(IconSize::Small).color(Color::Muted));
                let position = if index == 0 {
                    TabPosition::First
                } else if index == last_index {
                    TabPosition::Last
                } else {
                    TabPosition::Middle(index.cmp(&active_index.unwrap_or(0)))
                };
                let close_button = match show_close_button {
                    ShowCloseButton::Always => Some(IconButton::new("close tab", IconName::Close)),
                    ShowCloseButton::Hover => {
                        Some(IconButton::new("close tab", IconName::Close).visible_on_hover(""))
                    }
                    ShowCloseButton::Hidden => None,
                }
                .map(|button| {
                    button
                        .shape(IconButtonShape::Square)
                        .icon_color(Color::Muted)
                        .size(ButtonSize::None)
                        .icon_size(IconSize::Small)
                        .on_click({
                            let workspace = workspace.clone();
                            move |_, window, cx| {
                                workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.close_shared_tab(index, window, cx)
                                    })
                                    .log_err();
                            }
                        })
                });

                Tab::new(("shared-tab", index))
                    .position(position)
                    .close_side(close_side)
                    .toggle_state(is_active)
                    .on_click({
                        let workspace = workspace.clone();
                        move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    workspace.activate_shared_tab(
                                        SharedTabTarget::Index(index),
                                        window,
                                        cx,
                                    )
                                })
                                .log_err();
                        }
                    })
                    .on_aux_click({
                        let workspace = workspace.clone();
                        move |event, window, cx| {
                            if !event.is_middle_click() {
                                return;
                            }
                            workspace
                                .update(cx, |workspace, cx| {
                                    workspace.close_shared_tab(index, window, cx)
                                })
                                .log_err();
                            cx.stop_propagation();
                        }
                    })
                    .start_slot::<AnyElement>(render_tab_indicator(tab.item.boxed_clone(), cx))
                    .when_some(close_button, |tab, close_button| tab.end_slot(close_button))
                    .child(h_flex().gap_1().children(icon).child(label))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        Some(
            TabBar::new("shared-tab-bar")
                .children(tab_elements)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::test::{TestItem, TestProjectItem},
        pane::ActivatePreviousItem,
        tests::init_test,
    };
    use fs::FakeFs;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;

    async fn shared_tabs_workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "1.txt": "", "2.txt": "", "3.txt": "" }))
            .await;
        let project = Project::test(fs, ["root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.tab_bar.get_or_insert_default().shared = Some(true);
                })
            });
        });
        (workspace, cx)
    }

    fn file_item(id: u64, path: &str, cx: &mut VisualTestContext) -> Box<dyn ItemHandle> {
        Box::new(
            cx.new(|cx| {
                TestItem::new(cx).with_project_items(&[TestProjectItem::new(id, path, cx)])
            }),
        )
    }

    fn add_items(pane: &Entity<Pane>, items: &[&Box<dyn ItemHandle>], cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            for item in items {
                pane.add_item((*item).boxed_clone(), true, true, None, window, cx);
            }
        });
    }

    fn item_ids(items: impl IntoIterator<Item = Box<dyn ItemHandle>>) -> Vec<EntityId> {
        items.into_iter().map(|item| item.item_id()).collect()
    }

    #[gpui::test]
    async fn test_shared_tabs_list_each_file_once(cx: &mut TestAppContext) {
        let (workspace, cx) = shared_tabs_workspace(cx).await;
        let first = file_item(1, "1.txt", cx);
        let second = file_item(2, "2.txt", cx);
        let second_copy = file_item(2, "2.txt", cx);
        let third = file_item(3, "3.txt", cx);

        let left_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        add_items(&left_pane, &[&first, &second], cx);
        let right_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(left_pane.clone(), SplitDirection::Right, window, cx)
        });
        add_items(&right_pane, &[&third, &second_copy], cx);
        cx.run_until_parked();

        let shared_tab_items = workspace.read_with(cx, |workspace, cx| {
            item_ids(workspace.shared_tabs(cx).into_iter().map(|tab| tab.item))
        });
        assert_eq!(
            shared_tab_items,
            item_ids([first, second_copy, third]),
            "tabs keep their opening order, and a file open in both splits is listed once, \
             represented by the active split's copy"
        );
    }

    #[gpui::test]
    async fn test_switching_tabs_moves_items_from_other_splits(cx: &mut TestAppContext) {
        let (workspace, cx) = shared_tabs_workspace(cx).await;
        let terminal_like: Box<dyn ItemHandle> = Box::new(cx.new(TestItem::new));
        let third = file_item(3, "3.txt", cx);

        let left_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        add_items(&left_pane, &[&terminal_like], cx);
        let right_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(left_pane.clone(), SplitDirection::Right, window, cx)
        });
        add_items(&right_pane, &[&third], cx);
        cx.run_until_parked();

        right_pane.update_in(cx, |pane, window, cx| {
            pane.activate_previous_item(&ActivatePreviousItem::default(), window, cx)
        });
        cx.run_until_parked();

        let right_pane_active_item =
            right_pane.read_with(cx, |pane, _| pane.active_item().map(|item| item.item_id()));
        assert_eq!(
            right_pane_active_item,
            Some(terminal_like.item_id()),
            "the previous shared tab lives in the other split, so it moves into this one"
        );
    }

    #[gpui::test]
    async fn test_close_split_keeps_its_tabs(cx: &mut TestAppContext) {
        let (workspace, cx) = shared_tabs_workspace(cx).await;
        let first = file_item(1, "1.txt", cx);
        let second = file_item(2, "2.txt", cx);
        let second_copy = file_item(2, "2.txt", cx);
        let third = file_item(3, "3.txt", cx);

        let left_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        add_items(&left_pane, &[&first, &second], cx);
        let right_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(left_pane.clone(), SplitDirection::Right, window, cx)
        });
        add_items(&right_pane, &[&second_copy, &third], cx);
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.active_pane(), &right_pane);
            workspace.close_split(&CloseSplit, window, cx);
        });
        cx.run_until_parked();

        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.center.panes(), vec![&left_pane]);
            let left = left_pane.read(cx);
            assert_eq!(
                item_ids(left.items().map(|item| item.boxed_clone())),
                item_ids([first, second.boxed_clone(), third]),
                "only the file the remaining split didn't have moves over"
            );
            assert_eq!(
                left.active_item().map(|item| item.item_id()),
                Some(second.item_id()),
                "the remaining split keeps showing what it showed before"
            );
        });
    }
}
