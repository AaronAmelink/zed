//! The database actions that work wherever the focus is in the workspace.

use std::rc::Rc;

use database_client::{DatabaseKind, preview_statement};
use gpui::{
    App, AppContext as _, Context, Div, Entity, Focusable as _, SharedString, WeakEntity, Window,
};
use gpui_tokio::Tokio;
use util::ResultExt as _;
use workspace::{
    Workspace,
    notifications::{NotifyResultExt as _, NotifyTaskExt as _},
};

use crate::{
    AddConnection, DatabasePanel, Disconnect, EditConnection, EditConnections, NewQuery, OpenQuery,
    OpenQueryHistory, OpenSavedQuery, OpenTable, ShowTableStructure, ToggleFocus,
    choice_picker::{Choice, ChoicePicker},
    comparison_view::ComparisonView,
    connection_form::ConnectionForm,
    connection_store::{self, Connection, ConnectionId, ConnectionStore},
    error_message,
    history_picker::age,
    query_history::unix_seconds,
    query_view::{QueryTab, QueryView, SavedQuery},
    results_view::{self, ResultsView},
    structure_view::StructureView,
};

/// Which connections a command can work with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    /// One that takes queries.
    Queries,
    Any,
    /// Any one, but only connected ones are offered to choose from.
    Disconnecting,
}

impl Need {
    fn accepts(self, connection: &Connection) -> bool {
        match self {
            Need::Queries => connection
                .config
                .kind()
                .is_ok_and(|kind| kind != DatabaseKind::S3),
            Need::Any | Need::Disconnecting => true,
        }
    }

    fn offers(self, connection: &Connection, store: &ConnectionStore) -> bool {
        self.accepts(connection)
            && (self != Need::Disconnecting || store.is_connected(&connection.id))
    }
}

type ConnectionCommand =
    Rc<dyn Fn(ConnectionId, &mut Workspace, &mut Window, &mut Context<Workspace>)>;

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(results_view::submit_search);
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<DatabasePanel>(window, cx);
    });
    workspace.register_action(|_, _: &EditConnections, window, cx| {
        connection_store::open_connections_file(window, cx);
    });
    workspace.register_action(|workspace, _: &AddConnection, window, cx| {
        if let Some(store) = store(workspace, cx) {
            ConnectionForm::open(store, None, workspace, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &NewQuery, window, cx| {
        with_connection(workspace, Need::Queries, window, cx, new_query);
    });
    workspace.register_action(|workspace, _: &OpenQuery, window, cx| {
        with_connection(
            workspace,
            Need::Queries,
            window,
            cx,
            |connection, workspace, window, cx| {
                open_query(connection, QueryTab::Numbered(1), workspace, window, cx);
            },
        );
    });
    workspace.register_action(|workspace, _: &OpenSavedQuery, window, cx| {
        with_connection(workspace, Need::Queries, window, cx, open_saved_query);
    });
    workspace.register_action(|workspace, _: &OpenTable, window, cx| {
        with_connection(workspace, Need::Queries, window, cx, open_table);
    });
    workspace.register_action(|workspace, _: &ShowTableStructure, window, cx| {
        with_connection(workspace, Need::Queries, window, cx, pick_structure);
    });
    workspace.register_action(|workspace, _: &OpenQueryHistory, window, cx| {
        with_connection(workspace, Need::Queries, window, cx, open_history);
    });
    workspace.register_action(|workspace, _: &EditConnection, window, cx| {
        with_connection(workspace, Need::Any, window, cx, edit_connection);
    });
    workspace.register_action(|workspace, _: &Disconnect, window, cx| {
        with_connection(
            workspace,
            Need::Disconnecting,
            window,
            cx,
            |connection, workspace, _, cx| {
                if let Some(store) = store(workspace, cx) {
                    store.update(cx, |store, cx| store.disconnect(&connection, cx));
                }
            },
        );
    });
    workspace.register_action_renderer(register_tab_actions);
}

/// Keeps the actions of the active database tab available while the focus is elsewhere in its
/// pane, such as in the search bar.
fn register_tab_actions(
    element: Div,
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Div {
    let pane = workspace.active_pane().read(cx);
    if !pane.focus_handle(cx).contains_focused(window, cx) {
        return element;
    }
    let Some(item) = pane.active_item() else {
        return element;
    };
    if let Some(results) = item.downcast::<ResultsView>() {
        ResultsView::register_actions(element, &results, window)
    } else if let Some(query) = item.downcast::<QueryView>() {
        QueryView::register_actions(element, &query, window)
    } else if let Some(comparison) = item.downcast::<ComparisonView>() {
        ComparisonView::register_actions(element, &comparison, window)
    } else {
        element
    }
}

fn store(workspace: &Workspace, cx: &App) -> Option<Entity<ConnectionStore>> {
    Some(
        workspace
            .panel::<DatabasePanel>(cx)?
            .read(cx)
            .store()
            .clone(),
    )
}

/// The connection that a command is meant for: that of the active tab, else the one selected in
/// the focused panel, else the only one there is. `None` if the user has to choose.
fn implied_connection(
    workspace: &Workspace,
    need: Need,
    window: &Window,
    cx: &App,
) -> Option<ConnectionId> {
    let store = store(workspace, cx)?;
    let store = store.read(cx);
    let accepted = |id: &ConnectionId| {
        store
            .connection(id)
            .is_some_and(|connection| need.accepts(connection))
    };
    let of_active_tab = workspace.active_item(cx).and_then(|item| {
        if let Some(query) = item.downcast::<QueryView>() {
            Some(query.read(cx).connection_id().clone())
        } else if let Some(structure) = item.downcast::<StructureView>() {
            Some(structure.read(cx).connection_id().clone())
        } else if let Some(comparison) = item.downcast::<ComparisonView>() {
            Some(comparison.read(cx).connection_id().clone())
        } else {
            item.downcast::<ResultsView>()
                .map(|results| results.read(cx).connection_id().clone())
        }
    });
    let selected_in_panel = || {
        let panel = workspace.panel::<DatabasePanel>(cx)?;
        let panel = panel.read(cx);
        panel
            .focus_handle(cx)
            .contains_focused(window, cx)
            .then(|| panel.selected_connection())
            .flatten()
    };
    let only_one = || {
        let mut offered = store
            .connections()
            .iter()
            .filter(|connection| need.offers(connection, store));
        let first = offered.next()?;
        offered.next().is_none().then(|| first.id.clone())
    };
    of_active_tab
        .filter(accepted)
        .or_else(|| selected_in_panel().filter(accepted))
        .or_else(only_one)
}

/// Runs `command` for the implied connection, or for one that the user picks.
fn with_connection(
    workspace: &mut Workspace,
    need: Need,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    command: impl Fn(ConnectionId, &mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) {
    if let Some(connection) = implied_connection(workspace, need, window, cx) {
        command(connection, workspace, window, cx);
        return;
    }
    let Some(store) = store(workspace, cx) else {
        return;
    };
    let command: ConnectionCommand = Rc::new(command);
    let weak_workspace = workspace.weak_handle();
    let store = store.read(cx);
    let choices = store
        .connections()
        .iter()
        .filter(|connection| need.offers(connection, store))
        .map(|connection| {
            let id = connection.id.clone();
            let command = command.clone();
            Choice {
                label: id.name.clone(),
                detail: Some(match &id.project {
                    Some(project) => project.display().to_string().into(),
                    None => SharedString::from("All projects"),
                }),
                open: open_in_workspace(weak_workspace.clone(), move |workspace, window, cx| {
                    command(id.clone(), workspace, window, cx);
                }),
            }
        })
        .collect();
    let nothing_found = match need {
        Need::Queries => "No database connections",
        Need::Any => "No connections",
        Need::Disconnecting => "Nothing is connected",
    };
    if let Some(picker) = show_picker(workspace, "Select a connection…", nothing_found, window, cx)
    {
        picker.update(cx, |picker, cx| picker.show(Ok(choices), window, cx));
    }
}

fn open_in_workspace(
    workspace: WeakEntity<Workspace>,
    open: impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) -> Rc<dyn Fn(&mut Window, &mut App)> {
    Rc::new(move |window, cx| {
        workspace
            .update(cx, |workspace, cx| open(workspace, window, cx))
            .log_err();
    })
}

/// Opens an empty picker, or closes the one that is open.
pub(crate) fn show_picker(
    workspace: &mut Workspace,
    placeholder: &'static str,
    nothing_found: &'static str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<Entity<ChoicePicker>> {
    workspace.toggle_modal(window, cx, |window, cx| {
        ChoicePicker::new(placeholder, nothing_found, window, cx)
    });
    workspace.active_modal::<ChoicePicker>(cx)
}

pub(crate) fn new_query(
    connection: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_query(connection, QueryTab::New, workspace, window, cx);
}

pub(crate) fn open_query(
    connection: ConnectionId,
    tab: QueryTab,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_query_view(connection, tab, workspace, window, cx, |_, _, _| {});
}

/// Opens a query tab and then does something with it.
pub(crate) fn with_query_view(
    connection: ConnectionId,
    tab: QueryTab,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    then: impl FnOnce(&mut QueryView, &mut Window, &mut Context<QueryView>) + 'static,
) {
    let Some(store) = store(workspace, cx) else {
        return;
    };
    let view = QueryView::open(store, connection, tab, workspace, window, cx);
    cx.spawn_in(window, async move |_, cx| {
        let view = view.await?;
        view.update_in(cx, then)
    })
    .detach_and_notify_err(cx.weak_entity(), window, cx);
}

pub(crate) fn open_history(
    connection: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    with_query_view(
        connection,
        QueryTab::Recent,
        workspace,
        window,
        cx,
        |view, window, cx| view.open_history(&OpenQueryHistory, window, cx),
    );
}

fn edit_connection(
    id: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(store) = store(workspace, cx) else {
        return;
    };
    let Some(connection) = store.read(cx).connection(&id).cloned() else {
        return;
    };
    ConnectionForm::open(store, Some(connection), workspace, window, cx);
}

pub(crate) fn open_saved_query(
    connection: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(kind) = kind_of(&connection, workspace, cx) else {
        return;
    };
    let saved = QueryView::saved_queries(workspace, &connection, kind, cx);
    let Some(picker) = show_picker(
        workspace,
        "Open a saved query…",
        "No saved queries",
        window,
        cx,
    ) else {
        return;
    };
    let weak_workspace = cx.weak_entity();
    cx.spawn_in(window, async move |_, cx| {
        let choices = saved.await.map(|saved| {
            let now = unix_seconds();
            saved
                .into_iter()
                .map(|query| saved_query_choice(query, &connection, weak_workspace.clone(), now))
                .collect()
        });
        picker
            .update_in(cx, |picker, window, cx| {
                picker.show(choices.map_err(|error| error_message(&error)), window, cx);
            })
            .log_err();
    })
    .detach();
}

fn saved_query_choice(
    query: SavedQuery,
    connection: &ConnectionId,
    workspace: WeakEntity<Workspace>,
    now: i64,
) -> Choice {
    let SavedQuery {
        number,
        first_line,
        modified,
    } = query;
    let connection = connection.clone();
    let modified = modified
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok());
    Choice {
        label: format!("{number}  {first_line}").into(),
        detail: modified.map(|modified| age(modified, now).into()),
        open: open_in_workspace(workspace, move |workspace, window, cx| {
            let tab = QueryTab::Numbered(number);
            open_query(connection.clone(), tab, workspace, window, cx);
        }),
    }
}

fn kind_of(
    connection: &ConnectionId,
    workspace: &mut Workspace,
    cx: &mut Context<Workspace>,
) -> Option<DatabaseKind> {
    let store = store(workspace, cx)?;
    let kind = store.read(cx).connection(connection)?.config.kind();
    kind.notify_err(workspace, cx)
}

pub(crate) fn open_table(
    connection: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    pick_table(
        connection,
        "Open a table…",
        open_preview,
        workspace,
        window,
        cx,
    );
}

fn pick_structure(
    connection: ConnectionId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    pick_table(
        connection,
        "Show the structure of…",
        |connection, _, path, workspace, window, cx| {
            open_structure(connection, path.to_vec(), workspace, window, cx);
        },
        workspace,
        window,
        cx,
    );
}

pub(crate) fn open_structure(
    connection: ConnectionId,
    path: Vec<String>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace
        .items_of_type::<StructureView>(cx)
        .find(|view| view.read(cx).shows(&connection, &path));
    if let Some(view) = existing {
        workspace.activate_item(&view, true, true, window, cx);
        return;
    }
    let Some(store) = store(workspace, cx) else {
        return;
    };
    let languages = workspace.project().read(cx).languages().clone();
    let weak_workspace = workspace.weak_handle();
    let view = cx.new(|cx| {
        StructureView::new(
            store,
            weak_workspace,
            connection,
            path,
            languages,
            window,
            cx,
        )
    });
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

/// What to do with the table that was picked.
type TableCommand =
    fn(ConnectionId, DatabaseKind, &[String], &mut Workspace, &mut Window, &mut Context<Workspace>);

fn pick_table(
    connection: ConnectionId,
    placeholder: &'static str,
    command: TableCommand,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    const NOTHING_FOUND: &str = "No tables";

    let Some(store) = store(workspace, cx) else {
        return;
    };
    let Some(kind) = kind_of(&connection, workspace, cx) else {
        return;
    };
    let Some(mut picker) = show_picker(workspace, placeholder, NOTHING_FOUND, window, cx) else {
        return;
    };
    let prompts_before = store.read(cx).password_prompt_count();
    let weak_workspace = cx.weak_entity();
    let client = ConnectionStore::client(&store, &connection, weak_workspace.clone(), window, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let client = client.await;
        let was_prompted = store.read_with(cx, |store, _| {
            store.password_prompt_count() != prompts_before
        });
        // The password prompt took the place of the picker.
        if was_prompted && client.is_ok() {
            let reopened = workspace.update_in(cx, |workspace, window, cx| {
                show_picker(workspace, placeholder, NOTHING_FOUND, window, cx)
            })?;
            let Some(reopened) = reopened else {
                return Ok(());
            };
            picker = reopened;
        }
        let paths = match client {
            Ok(client) => Tokio::spawn_result(cx, async move { client.table_paths().await }).await,
            Err(error) => Err(error),
        };
        let is_shown = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<ChoicePicker>(cx)
                .is_some_and(|active| active == picker)
        })?;
        if !is_shown {
            // Without a picker to show it in, a failure to connect would go unnoticed.
            return if was_prompted {
                paths.map(|_| ())
            } else {
                Ok(())
            };
        }
        let choices = paths.map(|paths| {
            paths
                .into_iter()
                .map(|path| table_choice(path, kind, command, &connection, weak_workspace.clone()))
                .collect()
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.show(choices.map_err(|error| error_message(&error)), window, cx);
        })?;
        anyhow::Ok(())
    })
    .detach_and_notify_err(cx.weak_entity(), window, cx);
}

fn table_choice(
    path: Vec<String>,
    kind: DatabaseKind,
    command: TableCommand,
    connection: &ConnectionId,
    workspace: WeakEntity<Workspace>,
) -> Choice {
    let label = path.join(".").into();
    let connection = connection.clone();
    Choice {
        label,
        detail: None,
        open: open_in_workspace(workspace, move |workspace, window, cx| {
            command(connection.clone(), kind, &path, workspace, window, cx);
        }),
    }
}

/// Runs the statement that shows the first rows of a table, as opening it in the panel does.
pub(crate) fn open_preview(
    connection: ConnectionId,
    kind: DatabaseKind,
    path: &[String],
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(statement) = preview_statement(kind, path).notify_err(workspace, cx) else {
        return;
    };
    with_query_view(
        connection,
        QueryTab::Recent,
        workspace,
        window,
        cx,
        move |view, window, cx| view.run_statement(&statement, window, cx),
    );
}
