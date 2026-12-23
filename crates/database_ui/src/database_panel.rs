mod context_menu;

use std::{ops::Range, path::Path};

use anyhow::Result;
use collections::{HashMap, HashSet};
use database_client::{ConnectionColor, DatabaseKind, ExplorerNode, NodeKind, ObjectPreview};
use db::kvp::KeyValueStore;
use editor::Editor;
use gpui::{
    Action, AnyElement, App, AsyncWindowContext, BorrowAppContext as _, Context, Entity,
    EventEmitter, FocusHandle, Focusable, MouseDownEvent, Pixels, Render, ScrollStrategy,
    SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, px,
    uniform_list,
};
use gpui_tokio::Tokio;
use language::Buffer;
use menu::{Confirm, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use multi_buffer::MultiBuffer;
use settings::SettingsStore;
use ui::{Indicator, ListItem, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotifyTaskExt as _,
};

use crate::{
    AddConnection, CollapseSelectedEntry, Disconnect, EditConnection, EditConnections,
    ExpandSelectedEntry, NewQuery, OpenQuery, OpenQueryHistory, OpenSavedQuery, OpenTable, Refresh,
    ShowTableStructure, ToggleFocus, commands,
    connection_form::ConnectionForm,
    connection_store::{ConnectionId, ConnectionStore, connection_color},
    error_message,
    query_view::QueryTab,
};

const DATABASE_PANEL_KEY: &str = "DatabasePanel";
const DATABASE_PANEL_POSITION_KEY: &str = "database_panel_position";

/// Where an entry is in the tree: a connection, and the names of the nodes leading to it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Location {
    connection: ConnectionId,
    path: Vec<String>,
}

enum Children {
    Loading(#[expect(dead_code, reason = "dropping the task cancels it")] Task<()>),
    Loaded(Vec<ExplorerNode>),
    Failed(SharedString),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Connection,
    Node(NodeKind),
    /// Describes the children of the entry at the same location.
    Status {
        is_error: bool,
    },
}

#[derive(Clone)]
struct Entry {
    location: Location,
    kind: EntryKind,
    depth: usize,
    label: SharedString,
    detail: Option<SharedString>,
    color: Option<ConnectionColor>,
}

impl Entry {
    fn is_expandable(&self) -> bool {
        match self.kind {
            EntryKind::Connection => true,
            EntryKind::Node(kind) => kind.is_expandable(),
            EntryKind::Status { .. } => false,
        }
    }

    fn icon(&self) -> Option<IconName> {
        match self.kind {
            EntryKind::Connection => Some(IconName::Server),
            EntryKind::Node(kind) => match kind {
                NodeKind::Schema | NodeKind::Bucket => Some(IconName::Box),
                NodeKind::Table | NodeKind::Collection => Some(IconName::Table),
                NodeKind::View => Some(IconName::Eye),
                NodeKind::Folder => Some(IconName::Folder),
                NodeKind::Object => Some(IconName::File),
                NodeKind::Column | NodeKind::Notice => None,
            },
            EntryKind::Status { .. } => None,
        }
    }
}

pub struct DatabasePanel {
    store: Entity<ConnectionStore>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    position: DockPosition,
    children: HashMap<Location, Children>,
    expanded: HashSet<Location>,
    entries: Vec<Entry>,
    selected_index: usize,
    scroll_handle: UniformListScrollHandle,
    context_menu: Option<context_menu::OpenContextMenu>,
    _store_subscription: Subscription,
}

impl DatabasePanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, _, cx| Self::new(workspace, cx))
    }

    fn new(workspace: &Workspace, cx: &mut Context<Workspace>) -> Entity<Self> {
        let project = workspace.project().clone();
        let workspace = workspace.weak_handle();
        let position = KeyValueStore::global(cx)
            .read_kvp(DATABASE_PANEL_POSITION_KEY)
            .log_err()
            .flatten();
        cx.new(|cx| {
            let store = cx.new(|cx| ConnectionStore::new(project, cx));
            let store_subscription = cx.observe(&store, |this: &mut Self, _, cx| {
                this.forget_removed_connections(cx);
                this.update_entries(cx);
            });
            Self {
                store,
                workspace,
                focus_handle: cx.focus_handle(),
                position: match position.as_deref() {
                    Some("right") => DockPosition::Right,
                    _ => DockPosition::Left,
                },
                children: HashMap::default(),
                expanded: HashSet::default(),
                entries: Vec::new(),
                selected_index: 0,
                scroll_handle: UniformListScrollHandle::new(),
                context_menu: None,
                _store_subscription: store_subscription,
            }
        })
    }

    pub(crate) fn store(&self) -> &Entity<ConnectionStore> {
        &self.store
    }

    fn forget_removed_connections(&mut self, cx: &App) {
        let store = self.store.read(cx);
        // Loaded children without a client are from before the connection was changed.
        let outdated = self
            .children
            .iter()
            .filter(|(location, children)| {
                matches!(children, Children::Loaded(_)) && !store.is_connected(&location.connection)
            })
            .map(|(location, _)| location.connection.clone())
            .collect::<HashSet<_>>();
        let is_current =
            |id: &ConnectionId| store.connection(id).is_some() && !outdated.contains(id);
        self.children
            .retain(|location, _| is_current(&location.connection));
        self.expanded
            .retain(|location| is_current(&location.connection));
    }

    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .selected_entry()
            .map(|entry| (entry.location.clone(), entry.kind));
        let mut entries = Vec::new();
        for connection in self.store.read(cx).connections() {
            let location = Location {
                connection: connection.id.clone(),
                path: Vec::new(),
            };
            let kind_label = connection
                .config
                .kind()
                .map_or("", |database_kind| database_kind.label());
            entries.push(Entry {
                location: location.clone(),
                kind: EntryKind::Connection,
                depth: 0,
                label: connection.id.name.clone(),
                detail: Some(if connection.config.read_only {
                    kind_label.into()
                } else {
                    format!("{kind_label}, writable").into()
                }),
                color: connection.config.color,
            });
            if self.expanded.contains(&location) {
                self.push_children(&location, 1, &mut entries);
            }
        }
        self.entries = entries;
        self.selected_index = selected
            .and_then(|(location, kind)| {
                self.entries
                    .iter()
                    .position(|entry| entry.location == location && entry.kind == kind)
            })
            .unwrap_or(self.selected_index)
            .min(self.entries.len().saturating_sub(1));
        cx.notify();
    }

    fn push_children(&self, parent: &Location, depth: usize, entries: &mut Vec<Entry>) {
        let status = |label: SharedString, is_error| Entry {
            location: parent.clone(),
            kind: EntryKind::Status { is_error },
            depth,
            label,
            detail: None,
            color: None,
        };
        match self.children.get(parent) {
            None => {}
            Some(Children::Loading(_)) => entries.push(status("Loading…".into(), false)),
            Some(Children::Failed(error)) => entries.push(status(error.clone(), true)),
            Some(Children::Loaded(nodes)) if nodes.is_empty() => {
                entries.push(status("Empty".into(), false));
            }
            Some(Children::Loaded(nodes)) => {
                for node in nodes {
                    let mut location = parent.clone();
                    location.path.push(node.name.clone());
                    entries.push(Entry {
                        location: location.clone(),
                        kind: EntryKind::Node(node.kind),
                        depth,
                        label: node.name.clone().into(),
                        detail: node.detail.clone().map(SharedString::from),
                        color: None,
                    });
                    if self.expanded.contains(&location) {
                        self.push_children(&location, depth + 1, entries);
                    }
                }
            }
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.entries.get(self.selected_index)
    }

    pub(crate) fn selected_connection(&self) -> Option<ConnectionId> {
        self.selected_entry()
            .map(|entry| entry.location.connection.clone())
    }

    /// Runs something in the workspace, which may read the panel again, after this update.
    fn in_workspace(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        run: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
    ) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| run(workspace, window, cx))
                .log_err();
        });
    }

    /// Runs a query command for the selected connection, and leaves the command to the
    /// workspace if that one doesn't take queries.
    fn for_selected_connection(
        &mut self,
        command: fn(ConnectionId, &mut Workspace, &mut Window, &mut Context<Workspace>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self.selected_connection().filter(|connection| {
            self.database_kind(connection, cx)
                .is_some_and(|kind| kind != DatabaseKind::S3)
        }) else {
            cx.propagate();
            return;
        };
        self.in_workspace(window, cx, move |workspace, window, cx| {
            command(connection, workspace, window, cx);
        });
    }

    /// Leaves the action to the workspace, which asks for a table, if none is selected.
    fn show_table_structure(
        &mut self,
        _: &ShowTableStructure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.selected_entry().filter(|entry| {
            matches!(
                entry.kind,
                EntryKind::Node(NodeKind::Table | NodeKind::View | NodeKind::Collection)
            )
        }) else {
            cx.propagate();
            return;
        };
        let Location { connection, path } = entry.location.clone();
        self.in_workspace(window, cx, move |workspace, window, cx| {
            commands::open_structure(connection, path, workspace, window, cx);
        });
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected_index = index.min(self.entries.len().saturating_sub(1));
        self.scroll_handle
            .scroll_to_item(self.selected_index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected_index + 1, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected_index.saturating_sub(1), cx);
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select(0, cx);
    }

    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.select(usize::MAX, cx);
    }

    fn expand(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let needs_loading = !matches!(
            self.children.get(&location),
            Some(Children::Loading(_) | Children::Loaded(_))
        );
        self.expanded.insert(location.clone());
        if needs_loading {
            self.load_children(location, window, cx);
        }
        self.update_entries(cx);
    }

    fn load_children(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let client = ConnectionStore::client(
            &self.store,
            &location.connection,
            self.workspace.clone(),
            window,
            cx,
        );
        let task = cx.spawn({
            let location = location.clone();
            async move |this, cx| {
                let nodes = match client.await {
                    Ok(client) => {
                        let path = location.path.clone();
                        Tokio::spawn_result(cx, async move { client.children(&path).await }).await
                    }
                    Err(error) => Err(error),
                };
                this.update(cx, |this, cx| {
                    let children = match nodes {
                        Ok(nodes) => Children::Loaded(nodes),
                        Err(error) => Children::Failed(error_message(&error).into()),
                    };
                    this.children.insert(location, children);
                    this.update_entries(cx);
                })
                .log_err();
            }
        });
        self.children.insert(location, Children::Loading(task));
    }

    fn expand_selected_entry(
        &mut self,
        _: &ExpandSelectedEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.selected_entry().filter(|entry| entry.is_expandable()) else {
            return;
        };
        let location = entry.location.clone();
        if self.expanded.contains(&location) {
            self.select(self.selected_index + 1, cx);
        } else {
            self.expand(location, window, cx);
        }
    }

    fn collapse_selected_entry(
        &mut self,
        _: &CollapseSelectedEntry,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let depth = entry.depth;
        if entry.is_expandable() && self.expanded.remove(&entry.location) {
            self.update_entries(cx);
        } else if let Some(parent_index) = self.entries[..self.selected_index]
            .iter()
            .rposition(|entry| entry.depth < depth)
        {
            self.select(parent_index, cx);
        }
    }

    fn toggle_expanded(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        if self.expanded.remove(&location) {
            self.update_entries(cx);
        } else {
            self.expand(location, window, cx);
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        match entry.kind {
            EntryKind::Connection
            | EntryKind::Node(NodeKind::Schema | NodeKind::Bucket | NodeKind::Folder) => {
                self.toggle_expanded(entry.location, window, cx);
            }
            EntryKind::Node(NodeKind::Table | NodeKind::View | NodeKind::Collection) => {
                let Location { connection, path } = entry.location;
                let Some(kind) = self.database_kind(&connection, cx) else {
                    return;
                };
                self.in_workspace(window, cx, move |workspace, window, cx| {
                    commands::open_preview(connection, kind, &path, workspace, window, cx);
                });
            }
            EntryKind::Node(NodeKind::Object) => self.open_object(entry.location, window, cx),
            EntryKind::Node(NodeKind::Column | NodeKind::Notice) | EntryKind::Status { .. } => {}
        }
    }

    fn edit_connection(&mut self, _: &EditConnection, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_connection() {
            Some(id) => self.open_connection_form(&id, window, cx),
            None => cx.propagate(),
        }
    }

    fn open_connection_form(
        &mut self,
        id: &ConnectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self.store.read(cx).connection(id).cloned() else {
            return;
        };
        let store = self.store.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                ConnectionForm::open(store, Some(connection), workspace, window, cx);
            })
            .log_err();
    }

    fn database_kind(&self, id: &ConnectionId, cx: &App) -> Option<DatabaseKind> {
        self.store.read(cx).connection(id)?.config.kind().log_err()
    }

    fn open_object(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let client = ConnectionStore::client(
            &self.store,
            &location.connection,
            self.workspace.clone(),
            window,
            cx,
        );
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let client = client.await?;
            let path = location.path.clone();
            let ObjectPreview { text, truncated } =
                Tokio::spawn_result(cx, async move { client.read_object(&path).await }).await?;

            let name = location.path.last().cloned().unwrap_or_default();
            let languages = workspace.read_with(cx, |workspace, cx| {
                workspace.project().read(cx).languages().clone()
            })?;
            // Objects without a recognized extension open as plain text.
            let language = languages
                .load_language_for_file_path(Path::new(&name))
                .await
                .ok();
            workspace.update_in(cx, |workspace, window, cx| {
                let buffer = cx.new(|cx| {
                    let mut buffer = Buffer::local(text, cx);
                    buffer.set_language_registry(languages);
                    buffer.set_language(language, cx);
                    buffer
                });
                let title = if truncated {
                    format!("{name} (truncated)")
                } else {
                    name
                };
                let editor = cx.new(|cx| {
                    let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title));
                    let mut editor = Editor::for_multibuffer(buffer, None, window, cx);
                    editor.set_read_only(true);
                    editor
                });
                workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
            })
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = self.selected_entry().map(|entry| entry.location.clone()) else {
            return;
        };
        self.children.retain(|child, _| {
            child.connection != location.connection || !child.path.starts_with(&location.path)
        });
        let expanded = self
            .expanded
            .iter()
            .filter(|child| {
                child.connection == location.connection && child.path.starts_with(&location.path)
            })
            .cloned()
            .collect::<Vec<_>>();
        for location in expanded {
            self.load_children(location, window, cx);
        }
        self.update_entries(cx);
    }

    fn disconnect(&mut self, _: &Disconnect, _: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.selected_connection() else {
            cx.propagate();
            return;
        };
        self.children
            .retain(|location, _| location.connection != connection);
        self.expanded
            .retain(|location| location.connection != connection);
        self.store
            .update(cx, |store, cx| store.disconnect(&connection, cx));
        self.update_entries(cx);
    }

    fn render_entries(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let is_focused = self.focus_handle.is_focused(window);
        range
            .filter_map(|index| {
                let entry = self.entries.get(index)?;
                let label_color = match entry.kind {
                    EntryKind::Status { is_error: true } => Color::Error,
                    EntryKind::Status { is_error: false }
                    | EntryKind::Node(NodeKind::Column | NodeKind::Notice) => Color::Muted,
                    EntryKind::Connection
                        if !self.store.read(cx).is_connected(&entry.location.connection) =>
                    {
                        Color::Muted
                    }
                    EntryKind::Connection | EntryKind::Node(_) => Color::Default,
                };
                let is_selected = index == self.selected_index;
                let label = entry.label.clone();
                let color = entry.color.map(|color| connection_color(color, cx));
                let takes_queries = self
                    .database_kind(&entry.location.connection, cx)
                    .is_some_and(|kind| kind != DatabaseKind::S3);
                let buttons = (entry.kind == EntryKind::Connection).then(|| {
                    let id = entry.location.connection.clone();
                    h_flex()
                        .when(takes_queries, |buttons| {
                            let id = id.clone();
                            buttons.child(
                                IconButton::new(("new-query", index), IconName::SquarePlus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("New Query"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let id = id.clone();
                                        this.in_workspace(window, cx, |workspace, window, cx| {
                                            commands::new_query(id, workspace, window, cx);
                                        });
                                    })),
                            )
                        })
                        .child(
                            IconButton::new(("edit-connection", index), IconName::Pencil)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Edit Connection"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_connection_form(&id, window, cx);
                                })),
                        )
                });
                let item = ListItem::new(index)
                    .indent_level(entry.depth)
                    .indent_step_size(px(12.))
                    .toggle(
                        entry
                            .is_expandable()
                            .then(|| self.expanded.contains(&entry.location)),
                    )
                    .toggle_state(is_selected)
                    .focused(is_selected && is_focused)
                    .on_toggle(cx.listener(move |this, _, window, cx| {
                        this.select(index, cx);
                        if let Some(entry) = this.selected_entry().cloned() {
                            this.toggle_expanded(entry.location, window, cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.select(index, cx);
                        this.confirm(&Confirm, window, cx);
                    }))
                    .tooltip(Tooltip::text(label.clone()))
                    .when_some(buttons, |this, buttons| this.end_slot_on_hover(buttons))
                    .on_secondary_mouse_down(cx.listener(
                        move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            window.prevent_default();
                            this.open_context_menu(index, event.position, window, cx);
                        },
                    ))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .min_w_0()
                            .when_some(entry.icon(), |this, icon| {
                                this.child(
                                    Icon::new(icon).size(IconSize::Small).color(Color::Muted),
                                )
                            })
                            .when_some(color, |this, color| {
                                this.child(Indicator::dot().color(Color::Custom(color)))
                            })
                            .child(Label::new(label).color(label_color).single_line())
                            .when_some(entry.detail.clone(), |this, detail| {
                                this.child(
                                    Label::new(detail)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .single_line(),
                                )
                            }),
                    );
                Some(
                    div()
                        .debug_selector(move || format!("database-entry-{index}"))
                        .child(item)
                        .into_any_element(),
                )
            })
            .collect()
    }
}

impl Render for DatabasePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let file_error = self.store.read(cx).file_error().cloned();
        v_flex()
            .key_context("DatabasePanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| {
                this.for_selected_connection(commands::new_query, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenQuery, window, cx| {
                let open = |connection,
                            workspace: &mut Workspace,
                            window: &mut Window,
                            cx: &mut Context<Workspace>| {
                    let tab = QueryTab::Numbered(1);
                    commands::open_query(connection, tab, workspace, window, cx);
                };
                this.for_selected_connection(open, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSavedQuery, window, cx| {
                this.for_selected_connection(commands::open_saved_query, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenTable, window, cx| {
                this.for_selected_connection(commands::open_table, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenQueryHistory, window, cx| {
                this.for_selected_connection(commands::open_history, window, cx);
            }))
            .on_action(cx.listener(Self::show_table_structure))
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::disconnect))
            .on_action(cx.listener(Self::edit_connection))
            .child(
                h_flex()
                    .justify_between()
                    .p_1()
                    .pl_2()
                    .child(Label::new("Databases").size(LabelSize::Small))
                    .child(
                        h_flex()
                            .child(
                                IconButton::new("panel-new-query", IconName::SquarePlus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("New Query"))
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(NewQuery.boxed_clone(), cx);
                                    }),
                            )
                            .child(
                                IconButton::new("panel-refresh", IconName::ArrowCircle)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Refresh"))
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Refresh.boxed_clone(), cx);
                                    }),
                            )
                            .child(
                                IconButton::new("add-connection", IconName::Plus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Add Connection"))
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(AddConnection.boxed_clone(), cx);
                                    }),
                            )
                            .child(
                                IconButton::new("edit-connections", IconName::Settings)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Edit databases.json"))
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(EditConnections.boxed_clone(), cx);
                                    }),
                            ),
                    ),
            )
            .when_some(file_error, |this, error| {
                this.child(
                    div()
                        .px_2()
                        .pb_1()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .map(|this| {
                if self.entries.is_empty() {
                    this.child(
                        v_flex()
                            .px_2()
                            .gap_2()
                            .items_start()
                            .child(
                                Label::new("No connections for this project")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Button::new("add-first-connection", "Add Connection")
                                    .style(ButtonStyle::Outlined)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(AddConnection.boxed_clone(), cx);
                                    }),
                            ),
                    )
                } else {
                    this.child(
                        uniform_list(
                            "database-entries",
                            self.entries.len(),
                            cx.processor(Self::render_entries),
                        )
                        .track_scroll(&self.scroll_handle)
                        .flex_1(),
                    )
                }
            })
            .children(self.render_context_menu())
    }
}

impl Focusable for DatabasePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DatabasePanel {}

impl Panel for DatabasePanel {
    fn persistent_name() -> &'static str {
        "Database Panel"
    }

    fn panel_key() -> &'static str {
        DATABASE_PANEL_KEY
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        let position = match position {
            DockPosition::Right => "right",
            DockPosition::Left | DockPosition::Bottom => "left",
        };
        let key_value_store = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            key_value_store
                .write_kvp(DATABASE_PANEL_POSITION_KEY.into(), position.into())
                .await
        });
        // Docks only look for panels that moved when settings change.
        cx.update_global::<SettingsStore, _>(|_, _| {});
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(280.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Database Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}
