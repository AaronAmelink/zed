mod workflows;

use super::{query_file::file_name_for, *};
use crate::{
    CopyRows, ToggleVisualMode,
    cell_editor::CellEditor,
    database_panel::DatabasePanel,
    results_view::{ResultsStatus, vim::Mode},
};
use fs::Fs as _;
use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
use project::FakeFs;
use std::{ffi::OsStr, path::PathBuf, sync::Arc};
use tempfile::TempDir;
use workspace::{AppState, MultiWorkspace};

const SELECT_USERS: &str = "SELECT * FROM users ORDER BY id";

fn connection_id(project: Option<&str>, name: &str) -> ConnectionId {
    ConnectionId {
        project: project.map(PathBuf::from),
        name: name.to_string().into(),
    }
}

struct QueryViewTest<'a> {
    view: Entity<QueryView>,
    workspace: Entity<Workspace>,
    fs: Arc<FakeFs>,
    /// Holds the SQLite database that the "local" connection opens, and deletes it when dropped.
    directory: TempDir,
    cx: &'a mut VisualTestContext,
}

async fn setup_query_view<'a>(text: &str, cx: &'a mut TestAppContext) -> QueryViewTest<'a> {
    setup_connection(text, serde_json::json!({}), cx).await
}

/// `settings` adds to the entry of the connection in databases.json.
async fn setup_connection<'a>(
    text: &str,
    settings: serde_json::Value,
    cx: &'a mut TestAppContext,
) -> QueryViewTest<'a> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        if !cx.has_global::<settings::SettingsStore>() {
            AppState::test(cx);
        }
        editor::init(cx);
        gpui_tokio::init(cx);
        // Tests in one process would otherwise share the query history.
        cx.set_global(db::AppDatabase::test_new());
    });
    let directory = tempfile::tempdir().unwrap();
    let mut connection = serde_json::json!({
        "name": "local",
        "url": format!("sqlite:{}?mode=rwc", directory.path().join("test.db").display()),
        "read_only": false,
    });
    if let (Some(connection), Some(settings)) = (connection.as_object_mut(), settings.as_object()) {
        connection.extend(settings.clone());
    }
    let connections = serde_json::json!({ "connections": [connection] });
    let fs = FakeFs::new(cx.executor());
    fs.create_dir(paths::config_dir()).await.unwrap();
    fs.insert_file(
        paths::config_dir().join("databases.json"),
        connections.to_string().into_bytes(),
    )
    .await;
    let project = Project::test(fs.clone(), [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let panel_workspace = workspace.downgrade();
    let panel = cx
        .update(|window, cx| {
            let window_cx = window.to_async(cx);
            cx.spawn(async move |_| DatabasePanel::load(panel_workspace, window_cx).await)
        })
        .await
        .unwrap();
    let view = workspace.update_in(cx, |workspace, window, cx| {
        crate::commands::register(workspace);
        let store = panel.read(cx).store().clone();
        workspace.add_panel(panel.clone(), window, cx);
        let connection = connection_id(None, "local");
        let file = QueryFile::new(fs.clone(), &connection, DatabaseKind::Sqlite, 1);
        let buffer = cx.new(|cx| Buffer::local(text, cx));
        let weak_workspace = workspace.weak_handle();
        let view = cx.new(|cx| {
            QueryView::new(
                store,
                weak_workspace,
                connection,
                1,
                DatabaseKind::Sqlite,
                false,
                file,
                buffer,
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
        view
    });
    cx.run_until_parked();
    QueryViewTest {
        view,
        workspace,
        fs,
        directory,
        cx,
    }
}

async fn wait_for_query(view: &Entity<QueryView>, cx: &mut VisualTestContext) {
    view.condition(cx, |view, _| view.query_task.is_none())
        .await;
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        if let Status::Failed(message) = &view.status {
            panic!("the query failed: {message}");
        }
    });
}

async fn run(view: &Entity<QueryView>, statement: &str, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        view.run(statement.to_string(), window, cx)
    });
    wait_for_query(view, cx).await;
}

async fn create_users(view: &Entity<QueryView>, cx: &mut VisualTestContext) {
    run(
        view,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        cx,
    )
    .await;
    run(view, "INSERT INTO users VALUES (0, 'Ada'), (1, 'Bob')", cx).await;
}

fn results_views(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Vec<Entity<ResultsView>> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.items_of_type::<ResultsView>(cx).collect()
    })
}

fn pane_of<T: 'static>(
    workspace: &Entity<Workspace>,
    item: &Entity<T>,
    cx: &mut VisualTestContext,
) -> Entity<Pane> {
    workspace.read_with(cx, |workspace, _| {
        workspace.pane_for_item_id(item.entity_id()).unwrap()
    })
}

fn assert_editor_focused(view: &Entity<QueryView>, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        assert!(view.editor.focus_handle(cx).is_focused(window));
    });
}

fn copied(cx: &mut VisualTestContext) -> String {
    cx.read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default()
}

fn bind_vim_keys(cx: &mut TestAppContext) {
    cx.update(|cx| {
        vim::init(cx);
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| settings.vim_mode = Some(true));
        });
        for keymap in ["keymaps/default-linux.json", "keymaps/vim.json"] {
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx).unwrap(),
            );
        }
    });
}

fn split_results_below(cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.database = Some(settings::DatabaseSettingsContent {
                    results_location: Some(settings::ResultsLocation::SplitDown),
                });
            });
        });
    });
}

fn output(rows: usize) -> QueryOutput {
    QueryOutput {
        columns: vec!["id".into(), "name".into()],
        rows: (0..rows)
            .map(|row| vec![Some(row.to_string()), None])
            .collect(),
        ..QueryOutput::default()
    }
}

#[test]
fn test_query_files_do_not_collide() {
    assert_eq!(file_name_for(OsStr::new("dev_db-1")), "dev_db-1");
    assert_ne!(
        file_name_for(OsStr::new("a b")),
        file_name_for(OsStr::new("a/b"))
    );
    assert_ne!(
        file_name_for(OsStr::new("a b")),
        file_name_for(OsStr::new("a%20b"))
    );
}

#[gpui::test]
async fn test_runs_selection_or_statement_at_cursor(cx: &mut TestAppContext) {
    let QueryViewTest {
        view,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("SELECT 1;\nSELECT 2;", cx).await;
    let select = |start: usize, end: usize, cx: &mut VisualTestContext| {
        view.update_in(cx, |view, window, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(start)..MultiBufferOffset(end)]);
                });
            });
            view.statement_at_cursor(cx).unwrap()
        })
    };
    assert_eq!(select(12, 12, cx).as_deref(), Some("SELECT 2;"));
    assert_eq!(select(0, 8, cx).as_deref(), Some("SELECT 1"));
}

#[gpui::test]
async fn test_each_run_opens_a_tab_below_the_query(cx: &mut TestAppContext) {
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    let query_pane = pane_of(&workspace, &view, cx);
    split_results_below(cx);

    create_users(&view, cx).await;
    assert!(results_views(&workspace, cx).is_empty());
    view.read_with(cx, |view, _| {
        assert!(
            matches!(&view.status, Status::Finished(message) if message.starts_with("2 rows affected"))
        );
    });

    for _ in 0..3 {
        run(&view, SELECT_USERS, cx).await;
    }
    let results = results_views(&workspace, cx);
    assert_eq!(results.len(), 3);
    let results_pane = pane_of(&workspace, &results[0], cx);
    assert_ne!(results_pane, query_pane);
    for result in &results {
        assert_eq!(pane_of(&workspace, result, cx), results_pane);
    }
    results_pane.read_with(cx, |pane, cx| {
        let titles = pane
            .items()
            .map(|item| item.tab_content_text(0, cx))
            .collect::<Vec<_>>();
        assert_eq!(
            titles,
            ["local results 1", "local results 2", "local results 3"]
        );
        assert_eq!(
            pane.active_item().map(|item| item.item_id()),
            Some(results[2].entity_id())
        );
    });
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.panes().len(), 2);
        assert_eq!(workspace.active_pane(), &query_pane);
    });
    assert_editor_focused(&view, cx);

    // A result tab that was moved next to the query must not attract later results.
    workspace.update_in(cx, |_, window, cx| {
        workspace::move_item(
            &results_pane,
            &query_pane,
            results[2].entity_id(),
            1,
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    run(&view, SELECT_USERS, cx).await;
    let latest = results_views(&workspace, cx)
        .into_iter()
        .max_by_key(|result| result.entity_id())
        .unwrap();
    assert_eq!(pane_of(&workspace, &latest, cx), results_pane);

    for result in results_views(&workspace, cx) {
        let pane = pane_of(&workspace, &result, cx);
        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(result.entity_id(), false, true, window, cx);
        });
    }
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, _| assert_eq!(workspace.panes().len(), 1));

    run(&view, SELECT_USERS, cx).await;
    let results = results_views(&workspace, cx);
    assert_eq!(results.len(), 1);
    assert_ne!(pane_of(&workspace, &results[0], cx), query_pane);
}

#[gpui::test]
async fn test_vim_keys(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::test(cx);
    });
    bind_vim_keys(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view(
        "SELECT column1 AS id, NULL AS name FROM (VALUES (0), (1), (2));",
        cx,
    )
    .await;

    split_results_below(cx);

    cx.simulate_keystrokes("enter");
    wait_for_query(&view, cx).await;
    let results = results_views(&workspace, cx).remove(0);
    assert_editor_focused(&view, cx);

    cx.simulate_keystrokes("ctrl-w j");
    results.update_in(cx, |results, window, cx| {
        assert!(results.table.focus_handle(cx).is_focused(window));
    });
    cx.simulate_keystrokes("j y y");
    assert_eq!(copied(cx), "1,\n");
    cx.simulate_keystrokes("l y l");
    assert_eq!(copied(cx), "");
    cx.simulate_keystrokes("g g 0 v shift-g y");
    assert_eq!(copied(cx), "0\n1\n2\n");
    results.read_with(cx, |results, _| assert_eq!(results.mode, Mode::Normal));

    cx.simulate_keystrokes("ctrl-w k");
    assert_editor_focused(&view, cx);
}

#[gpui::test]
async fn test_focusing_results_before_they_are_sorted_selects_a_cell(cx: &mut TestAppContext) {
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    run(&view, "SELECT 1", cx).await;
    view.update_in(cx, |view, window, cx| {
        view.show_result(
            "SELECT id, name FROM users".into(),
            Vec::new(),
            Ok((output(2), Duration::ZERO)),
            window,
            cx,
        );
    });
    let results = workspace.update_in(cx, |workspace, window, cx| {
        let results = workspace
            .items_of_type::<ResultsView>(cx)
            .max_by_key(|results| results.entity_id())
            .unwrap();
        assert_eq!(results.read(cx).table.read(cx).focused_cell(), None);
        workspace.activate_item(&results, true, true, window, cx);
        results
    });
    cx.run_until_parked();
    results.update_in(cx, |results, window, cx| {
        let table = results.table.read(cx);
        assert!(results.table.focus_handle(cx).is_focused(window));
        assert_eq!(table.focused_cell(), Some((0, 0)));
    });

    results.update_in(cx, |results, window, cx| {
        window.dispatch_action(Box::new(ToggleVisualMode), cx);
        assert_eq!(results.mode, Mode::Normal);
    });
    cx.run_until_parked();
    results.read_with(cx, |results, _| assert_eq!(results.mode, Mode::Visual));
    cx.update(|window, cx| window.dispatch_action(Box::new(CopyRows), cx));
    cx.run_until_parked();
    results.read_with(cx, |results, _| assert_eq!(results.mode, Mode::Normal));
    assert_eq!(copied(cx), "0,\n");
}

#[gpui::test]
async fn test_saves_query_text(cx: &mut TestAppContext) {
    let QueryViewTest {
        view,
        workspace,
        fs,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let save = view.update_in(cx, |view, window, cx| {
        view.editor
            .update(cx, |editor, cx| editor.set_text("SELECT 3;", window, cx));
        assert!(view.is_dirty(cx));
        view.save(SaveOptions::default(), project, window, cx)
    });
    save.await.unwrap();

    let path = view.read_with(cx, |view, cx| {
        assert!(!view.is_dirty(cx));
        view.file.path.clone()
    });
    assert_eq!(fs.load(&path).await.unwrap(), "SELECT 3;");
}

#[gpui::test]
async fn test_panel_loads(cx: &mut TestAppContext) {
    let QueryViewTest {
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    let workspace = workspace.downgrade();
    let panel = cx
        .update(|window, cx| {
            let window_cx = window.to_async(cx);
            cx.spawn(async move |_| DatabasePanel::load(workspace, window_cx).await)
        })
        .await;
    assert!(panel.is_ok());
}
