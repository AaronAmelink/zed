//! What right-clicking an entry of the tree offers.

use database_client::{DatabaseKind, NodeKind, SqlDialect, object_url, preview_statement};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, Focusable as _, Pixels, Point, Subscription,
    Window, anchored, deferred,
};
use menu::Confirm;
use ui::{ContextMenu, prelude::*};
use util::ResultExt as _;
use workspace::notifications::{NotifyResultExt as _, NotifyTaskExt as _};

use super::{DatabasePanel, Entry, EntryKind, Location};
use crate::{
    Disconnect, EditConnection, NewQuery, OpenQuery, OpenQueryHistory, OpenSavedQuery, OpenTable,
    Refresh, ShowTableStructure, commands,
    connection_form::confirm_removal,
    connection_store::{ConnectionId, ConnectionStore},
    query_view::QueryTab,
};

pub(super) struct OpenContextMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    _subscription: Subscription,
}

/// The name of an entry with those of its ancestors, quoted as statements need it.
fn qualified_name(kind: DatabaseKind, path: &[String]) -> String {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => path
            .iter()
            .map(|name| dialect.quote_identifier(name))
            .collect::<Vec<_>>()
            .join("."),
        None => path.join("."),
    }
}

fn copy(text: String) -> impl Fn(&mut Window, &mut App) {
    move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
}

impl DatabasePanel {
    /// Selects the entry and shows what can be done with it.
    pub(super) fn open_context_menu(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.focus_handle.focus(window, cx);
        self.select(index, cx);
        let Some(menu) = self
            .selected_entry()
            .cloned()
            .and_then(|entry| self.entry_menu(entry, window, cx))
        else {
            return;
        };
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    this.focus_handle.focus(window, cx);
                }
                this.context_menu = None;
                cx.notify();
            });
        self.context_menu = Some(OpenContextMenu {
            menu,
            position,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn entry_menu(
        &mut self,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ContextMenu>> {
        let Location { connection, path } = entry.location;
        let config = self.store.read(cx).connection(&connection)?.config.clone();
        let kind = config.kind().log_err()?;
        let is_connected = self.store.read(cx).is_connected(&connection);
        let name = path.last().cloned().unwrap_or_default();
        let focus_handle = self.focus_handle.clone();
        let panel = cx.entity();
        let open = window.handler_for(&panel, |this, window, cx| {
            this.confirm(&Confirm, window, cx);
        });

        Some(match entry.kind {
            EntryKind::Connection => {
                let remove = window.handler_for(&panel, {
                    let connection = connection.clone();
                    move |this, window, cx| this.remove_connection(&connection, window, cx)
                });
                ContextMenu::build(window, cx, move |menu, _, _| {
                    let menu = menu.context(focus_handle);
                    let menu = if kind == DatabaseKind::S3 {
                        menu
                    } else {
                        menu.action("New Query", Box::new(NewQuery))
                            .action("Open Query", Box::new(OpenQuery))
                            .action("Open Table…", Box::new(OpenTable))
                            .action("Saved Queries…", Box::new(OpenSavedQuery))
                            .action("Query History", Box::new(OpenQueryHistory))
                            .separator()
                    };
                    let menu = menu.action("Refresh", Box::new(Refresh));
                    let menu = if is_connected {
                        menu.action("Disconnect", Box::new(Disconnect))
                    } else {
                        menu
                    };
                    menu.separator()
                        .action("Edit Connection", Box::new(EditConnection))
                        .entry("Remove Connection…", None, remove)
                })
            }
            EntryKind::Node(NodeKind::Table | NodeKind::View | NodeKind::Collection) => {
                let new_query = window.handler_for(&panel, {
                    let path = path.clone();
                    move |this, window, cx| {
                        this.new_query_with_select(connection.clone(), kind, &path, window, cx);
                    }
                });
                let qualified_name = qualified_name(kind, &path);
                ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.context(focus_handle)
                        .entry("Open", None, open)
                        .entry("New Query With SELECT", None, new_query)
                        .entry("Copy Name", None, copy(name))
                        .entry("Copy Qualified Name", None, copy(qualified_name))
                        .separator()
                        .action("Show Structure", Box::new(ShowTableStructure))
                        .action("Refresh", Box::new(Refresh))
                })
            }
            EntryKind::Node(NodeKind::Column) => ContextMenu::build(window, cx, |menu, _, _| {
                menu.entry("Copy Name", None, copy(name))
            }),
            EntryKind::Node(
                node_kind @ (NodeKind::Object | NodeKind::Bucket | NodeKind::Folder),
            ) => {
                let url = object_url(&config.url, &path)?;
                ContextMenu::build(window, cx, move |menu, _, _| {
                    let menu = menu.context(focus_handle);
                    if node_kind == NodeKind::Object {
                        menu.entry("Open", None, open)
                            .entry("Copy s3:// URL", None, copy(url))
                    } else {
                        menu.entry("Copy s3:// URL", None, copy(url))
                            .action("Refresh", Box::new(Refresh))
                    }
                })
            }
            EntryKind::Node(NodeKind::Schema | NodeKind::Notice) | EntryKind::Status { .. } => {
                return None;
            }
        })
    }

    fn new_query_with_select(
        &mut self,
        connection: ConnectionId,
        kind: DatabaseKind,
        path: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let statement = preview_statement(kind, path);
        self.in_workspace(window, cx, move |workspace, window, cx| {
            if let Some(statement) = statement.notify_err(workspace, cx) {
                commands::with_query_view(
                    connection,
                    QueryTab::New,
                    workspace,
                    window,
                    cx,
                    move |view, window, cx| view.insert_statement(&statement, window, cx),
                );
            }
        });
    }

    fn remove_connection(
        &mut self,
        connection: &ConnectionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_confirmed = confirm_removal(&connection.name, window, cx);
        let store = self.store.clone();
        let connection = connection.clone();
        cx.spawn(async move |_, cx| {
            if is_confirmed.await {
                cx.update(|cx| {
                    ConnectionStore::change_connection(&store, Some(connection), None, None, cx)
                })
                .await?;
            }
            anyhow::Ok(())
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    pub(super) fn render_context_menu(&self) -> Option<impl IntoElement> {
        self.context_menu.as_ref().map(|open| {
            deferred(
                anchored()
                    .position(open.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(open.menu.clone()),
            )
            .with_priority(1)
        })
    }
}
