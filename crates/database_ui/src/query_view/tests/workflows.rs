//! Drives the grid with keystrokes against a real SQLite database.

use std::time::Duration;

use gpui::{TestAppContext, VisualTestContext};
use workspace::{Pane, SplitDirection};

use super::*;
use crate::{
    change_review::ChangeReview, export_format_picker::ExportFormatPicker,
    history_picker::HistoryPicker, query_history::QueryHistoryDb,
};

/// Lets work on other threads finish, which `run_until_parked` doesn't wait for.
fn wait_until(
    cx: &mut VisualTestContext,
    what: &str,
    mut is_done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    for _ in 0..1_000 {
        cx.run_until_parked();
        if is_done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {what}");
}

fn wait_for_task(results: &Entity<ResultsView>, cx: &mut VisualTestContext) {
    wait_until(cx, "the results to finish", |cx| {
        results.read_with(cx, |results, _| results.task.is_none())
    });
}

fn review(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<Vec<String>> {
    workspace.read_with(cx, |workspace, cx| {
        let review = workspace.active_modal::<ChangeReview>(cx)?;
        Some(
            review
                .read(cx)
                .statements()
                .iter()
                .map(|statement| statement.to_string())
                .collect(),
        )
    })
}

fn wait_for_review(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    wait_until(cx, "the review", |cx| review(workspace, cx).is_some());
    review(workspace, cx).unwrap()
}

/// Opens the cell editor on the focused cell and replaces the text in it.
fn edit_cell(workspace: &Entity<Workspace>, text: &str, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("i");
    wait_until(cx, "the cell editor", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<CellEditor>(cx).is_some()
        })
    });
    cx.simulate_keystrokes("g g 0 d shift-g i");
    cx.simulate_input(text);
    cx.simulate_keystrokes("escape enter");
    cx.run_until_parked();
}

/// The text that the grid shows, by row in the order shown.
fn shown(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Vec<String> {
    results.update_in(cx, |results, window, cx| {
        let focused = results.table.read(cx).focused_cell();
        let rows = results.table.read(cx).visible_rows();
        let mut shown = Vec::new();
        for row in rows {
            results.table.update(cx, |table, cx| {
                table.select_cell(row, 0, window, cx);
                shown.push(table.selected_rows_text().unwrap().trim_end().to_string());
            });
        }
        if let Some((row, column)) = focused {
            results
                .table
                .update(cx, |table, cx| table.select_cell(row, column, window, cx));
        }
        shown
    })
}

fn change_count(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> usize {
    results.read_with(cx, |results, cx| {
        assert_eq!(results.is_dirty(cx), !results.staged.is_empty());
        results.staged.change_count()
    })
}

fn status(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> String {
    results.read_with(cx, |results, _| match &results.status {
        ResultsStatus::Finished(message) | ResultsStatus::Failed(message) => message.to_string(),
        ResultsStatus::Idle | ResultsStatus::Working(_) | ResultsStatus::Cancelling => {
            String::new()
        }
    })
}

/// Runs a query and moves the focus to its results.
async fn open_results(
    view: &Entity<QueryView>,
    workspace: &Entity<Workspace>,
    statement: &str,
    cx: &mut VisualTestContext,
) -> Entity<ResultsView> {
    run(view, statement, cx).await;
    let results = results_views(workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    results
}

/// The users as the database has them now.
async fn stored_users(
    view: &Entity<QueryView>,
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Vec<(String, String)> {
    let results = open_results(view, workspace, SELECT_USERS, cx).await;
    let stored = results.read_with(cx, |results, _| {
        results
            .rows
            .iter()
            .map(|row| {
                let text = |column: usize| row[column].clone().unwrap_or_default().to_string();
                (text(0), text(1))
            })
            .collect()
    });
    let pane = pane_of(workspace, &results, cx);
    pane.update_in(cx, |pane, window, cx| {
        pane.remove_item(results.entity_id(), false, false, window, cx);
    });
    cx.run_until_parked();
    stored
}

fn users(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect()
}

fn init_vim(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::test(cx);
    });
    bind_vim_keys(cx);
    cx.update(|cx| {
        command_palette::init(cx);
    });
}

#[gpui::test]
async fn test_stages_edits_and_saves_them_after_review(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    cx.simulate_keystrokes("j l");
    edit_cell(&workspace, "Eve", cx);
    assert_eq!(shown(&results, cx), ["0\tAda", "1\tEve"]);
    assert_eq!(change_count(&results, cx), 1);

    cx.simulate_keystrokes("u");
    assert_eq!(shown(&results, cx), ["0\tAda", "1\tBob"]);
    assert_eq!(change_count(&results, cx), 0);
    cx.simulate_keystrokes("ctrl-r");
    assert_eq!(change_count(&results, cx), 1);

    // Setting the value that the database has unstages the cell.
    cx.simulate_keystrokes("j l");
    edit_cell(&workspace, "Bob", cx);
    assert_eq!(change_count(&results, cx), 0);
    edit_cell(&workspace, "Eve", cx);

    let update = ["UPDATE \"users\" SET \"name\" = 'Eve' WHERE \"id\" = '1';"];
    cx.simulate_keystrokes(": w enter");
    let statements = wait_for_review(&workspace, cx);
    assert_eq!(statements.len(), 1);
    assert!(
        statements[0].starts_with("UPDATE"),
        "{statements:?}, {update:?}"
    );

    cx.simulate_keystrokes("escape");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 1);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("0", "Ada"), ("1", "Bob")])
    );

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);
    assert_eq!(status(&results, cx), "Saved 1 change");
    assert_eq!(shown(&results, cx), ["0\tAda", "1\tEve"]);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("0", "Ada"), ("1", "Eve")])
    );
}

#[gpui::test]
async fn test_failed_save_keeps_the_changes_staged(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    // The name column rejects nulls.
    cx.simulate_keystrokes("l i");
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-shift-delete");
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 1);
    assert!(
        status(&results, cx).contains("NOT NULL"),
        "{}",
        status(&results, cx)
    );
}

#[gpui::test]
async fn test_inserts_duplicates_and_deletes_rows(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    cx.simulate_keystrokes("o");
    assert_eq!(
        shown(&results, cx),
        ["0\tAda", "1\tBob", "DEFAULT\tDEFAULT"]
    );
    cx.simulate_keystrokes("shift-g l");
    edit_cell(&workspace, "Cy", cx);
    assert_eq!(shown(&results, cx)[2], "DEFAULT\tCy");

    cx.simulate_keystrokes("g g 0 y p");
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx)[3], "DEFAULT\tAda");
    results.read_with(cx, |results, cx| {
        assert_eq!(results.table.read(cx).focused_cell(), Some((3, 0)));
    });
    cx.simulate_keystrokes("d d");
    assert_eq!(shown(&results, cx).len(), 3);
    assert_eq!(change_count(&results, cx), 1);

    cx.simulate_keystrokes("g g j d d");
    assert_eq!(change_count(&results, cx), 2);
    cx.simulate_keystrokes("d d");
    assert_eq!(change_count(&results, cx), 1);
    cx.simulate_keystrokes("g g v j d");
    assert_eq!(change_count(&results, cx), 3);
    results.read_with(cx, |results, _| assert!(!results.is_visual_mode));
    cx.simulate_keystrokes("u g g d d");
    assert_eq!(change_count(&results, cx), 2);

    // Yanking still works next to duplicating.
    cx.simulate_keystrokes("y y");
    assert_eq!(copied(cx), "0\tAda\n");

    cx.simulate_keystrokes("ctrl-s");
    let statements = wait_for_review(&workspace, cx);
    assert_eq!(statements.len(), 2);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);
    assert_eq!(shown(&results, cx), ["1\tBob", "2\tCy"]);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("1", "Bob"), ("2", "Cy")])
    );
}

#[gpui::test]
async fn test_adds_the_first_row_of_an_empty_table(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    run(&view, "DELETE FROM users WHERE id >= 0", cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;
    assert!(shown(&results, cx).is_empty());

    cx.simulate_keystrokes("o");
    assert_eq!(shown(&results, cx), ["DEFAULT\tDEFAULT"]);
    edit_cell(&workspace, "7", cx);
    cx.simulate_keystrokes("l");
    edit_cell(&workspace, "Dee", cx);
    cx.simulate_keystrokes("ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("7", "Dee")])
    );
}

#[gpui::test]
async fn test_confirming_an_untouched_cell_changes_nothing(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    run(
        &view,
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)",
        cx,
    )
    .await;
    run(&view, "INSERT INTO notes VALUES (1, NULL)", cx).await;
    let results = open_results(&view, &workspace, "SELECT * FROM notes", cx).await;

    cx.simulate_keystrokes("g g 0 l i");
    wait_until(cx, "the cell editor", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<CellEditor>(cx).is_some()
        })
    });
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_modal::<CellEditor>(cx).is_none());
    });
    assert_eq!(change_count(&results, cx), 0);
}

#[gpui::test]
async fn test_edits_the_row_that_a_sorted_grid_shows(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;
    results.update(cx, |results, cx| {
        results
            .table
            .update(cx, |table, cx| table.sort_descending(0, cx));
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("o");
    assert_eq!(
        shown(&results, cx),
        ["1\tBob", "0\tAda", "DEFAULT\tDEFAULT"]
    );
    cx.simulate_keystrokes("u g g l");
    edit_cell(&workspace, "Robert", cx);
    cx.simulate_keystrokes("ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("0", "Ada"), ("1", "Robert")])
    );
}

#[gpui::test]
async fn test_closing_unsaved_results_asks_first(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;

    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;
    cx.simulate_keystrokes("d d ctrl-w c");
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(results_views(&workspace, cx).len(), 1);

    cx.simulate_keystrokes("ctrl-w c");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_until(cx, "the tab to close", |cx| {
        results_views(&workspace, cx).is_empty()
    });
    drop(results);
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("1", "Bob")])
    );

    open_results(&view, &workspace, SELECT_USERS, cx).await;
    cx.simulate_keystrokes("d d ctrl-w c");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Don't Save");
    wait_until(cx, "the tab to close", |cx| {
        results_views(&workspace, cx).is_empty()
    });
    assert_eq!(
        stored_users(&view, &workspace, cx).await,
        users(&[("1", "Bob")])
    );
}

#[gpui::test]
async fn test_refuses_edits_after_the_query_editor_closes(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;
    let query_pane = pane_of(&workspace, &view, cx);
    query_pane.update_in(cx, |pane, window, cx| {
        pane.remove_item(view.entity_id(), false, false, window, cx);
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();

    for keys in ["i", "o", "d d", "g d"] {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        assert!(status(&results, cx).contains("was closed"), "{keys}");
        assert_eq!(change_count(&results, cx), 0, "{keys}");
    }
}

#[gpui::test]
async fn test_follows_foreign_keys(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    run(
        &view,
        "CREATE TABLE posts (id INTEGER PRIMARY KEY, author INTEGER REFERENCES users(id))",
        cx,
    )
    .await;
    run(&view, "INSERT INTO posts VALUES (7, 1)", cx).await;
    let results = open_results(&view, &workspace, "SELECT * FROM posts", cx).await;

    cx.simulate_keystrokes("g d");
    wait_for_task(&results, cx);
    assert_eq!(status(&results, cx), "This cell has no foreign key");

    cx.simulate_keystrokes("l g d");
    wait_until(cx, "the referenced row", |cx| {
        results_views(&workspace, cx).len() == 2
    });
    let referenced = results_views(&workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap();
    referenced.read_with(cx, |referenced, _| {
        assert_eq!(referenced.rows.len(), 1);
        assert_eq!(referenced.rows[0][1].as_deref(), Some("Bob"));
    });
}

#[gpui::test]
async fn test_records_and_searches_history(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    for statement in ["SELECT 1", "SELECT 2\nAS two", "SELECT 3", "SELECT 3"] {
        run(&view, statement, cx).await;
    }
    let history = cx.update(|_, cx| QueryHistoryDb::global(cx));
    history.write(|_| ()).await;
    let statements = history
        .statements(&connection_id(None, "local"))
        .unwrap()
        .into_iter()
        .map(|entry| entry.statement)
        .collect::<Vec<_>>();
    assert_eq!(statements, ["SELECT 3", "SELECT 2\nAS two", "SELECT 1"]);

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&view, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("g shift-h");
    cx.run_until_parked();
    let picker = workspace.read_with(cx, |workspace, cx| {
        workspace.active_modal::<HistoryPicker>(cx).unwrap()
    });
    cx.simulate_input("two");
    cx.run_until_parked();
    picker.read_with(cx, |picker, cx| {
        assert_eq!(picker.picker.read(cx).delegate.matches.len(), 1);
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.update_in(cx, |view, _, cx| {
        assert_eq!(view.editor.read(cx).text(cx), "SELECT 2\nAS two");
        assert_eq!(
            view.statement_at_cursor(cx).unwrap().as_deref(),
            Some("SELECT 2\nAS two")
        );
        assert!(view.query_task.is_none());
    });
}

#[gpui::test]
async fn test_exports_the_rows_as_shown(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        fs,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;
    results.update(cx, |results, cx| {
        results
            .table
            .update(cx, |table, cx| table.sort_descending(0, cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("o");

    let choose_format = |downs: usize, keys: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes(keys);
        wait_until(cx, "the format picker", |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<ExportFormatPicker>(cx).is_some()
            })
        });
        for _ in 0..downs {
            cx.simulate_keystrokes("j");
        }
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };

    let exports = [
        ("csv", "id,name\n1,Bob\n0,Ada\n"),
        ("json", "\"name\": \"Bob\""),
        ("sql", "INSERT INTO \"users\""),
    ];
    for (downs, (extension, expected)) in exports.into_iter().enumerate() {
        choose_format(downs, "g e", cx);
        let path = paths::home_dir().join(format!("export.{extension}"));
        fs.create_dir(paths::home_dir()).await.unwrap();
        cx.simulate_new_path_selection({
            let path = path.clone();
            move |_| Some(path)
        });
        wait_for_task(&results, cx);
        let written = fs.load(&path).await.unwrap();
        assert!(written.contains(expected), "{written}");
        assert!(!written.contains("DEFAULT"), "{written}");
        assert!(
            status(&results, cx).contains("unsaved changes were left out"),
            "{}",
            status(&results, cx)
        );

        choose_format(downs, "g y", cx);
        wait_for_task(&results, cx);
        assert_eq!(copied(cx), written);
    }
}

#[gpui::test]
async fn test_loads_more_rows(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    let statement = "WITH RECURSIVE numbers(number) AS \
        (SELECT 1 UNION ALL SELECT number + 1 FROM numbers WHERE number < 2500) \
        SELECT number FROM numbers";
    let results = open_results(&view, &workspace, statement, cx).await;
    cx.simulate_keystrokes("j j");

    for expected in [2_000, 2_500] {
        cx.simulate_keystrokes("g m");
        wait_for_task(&results, cx);
        results.read_with(cx, |results, cx| {
            assert_eq!(results.rows.len(), expected);
            assert_eq!(results.table.read(cx).focused_cell(), Some((2, 0)));
        });
    }
    cx.simulate_keystrokes("g m");
    assert_eq!(status(&results, cx), "All rows of this result are loaded");
}

#[gpui::test]
async fn test_asks_before_risky_statements(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    assert!(!cx.has_pending_prompt());

    view.update_in(cx, |view, window, cx| {
        view.run("DELETE FROM users".into(), window, cx)
    });
    cx.run_until_parked();
    let (message, detail) = cx.pending_prompt().unwrap();
    assert!(message.contains("local"), "{message}");
    assert!(detail.starts_with("Risk:"), "{detail}");
    cx.simulate_prompt_answer("Cancel");
    wait_for_query(&view, cx).await;
    assert_eq!(stored_users(&view, &workspace, cx).await.len(), 2);

    view.update_in(cx, |view, window, cx| {
        view.run("DELETE FROM users".into(), window, cx)
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Run");
    wait_for_query(&view, cx).await;
    run(&view, "SELECT count(*) FROM users", cx).await;
    let count = results_views(&workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap();
    count.read_with(cx, |count, _| {
        assert_eq!(count.rows[0][0].as_deref(), Some("0"));
    });
}

#[gpui::test]
async fn test_guarded_connections_confirm_every_write(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        cx,
        directory: _directory,
        ..
    } = setup_connection(
        "",
        serde_json::json!({ "confirm_writes": true, "color": "red" }),
        cx,
    )
    .await;
    view.update_in(cx, |view, window, cx| {
        view.run("CREATE TABLE things (id INTEGER)".into(), window, cx)
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Run");
    wait_for_query(&view, cx).await;

    run(&view, "SELECT * FROM things", cx).await;
    assert!(!cx.has_pending_prompt());
}

#[gpui::test]
async fn test_only_closing_cancels_a_running_query(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    run(&view, "SELECT 1", cx).await;
    let slow = "WITH RECURSIVE numbers(number) AS \
        (SELECT 1 UNION ALL SELECT number + 1 FROM numbers WHERE number < 3000000) \
        SELECT count(*) FROM numbers";

    view.update_in(cx, |view, window, cx| view.run(slow.into(), window, cx));
    cx.run_until_parked();
    let source = pane_of(&workspace, &view, cx);
    let destination: Entity<Pane> = workspace.update_in(cx, |workspace, window, cx| {
        workspace.split_pane(source.clone(), SplitDirection::Right, window, cx)
    });
    workspace.update_in(cx, |_, window, cx| {
        workspace::move_item(&source, &destination, view.entity_id(), 0, true, window, cx);
    });
    wait_for_query(&view, cx).await;
    view.read_with(cx, |view, _| {
        assert!(matches!(&view.status, Status::Finished(message) if message.starts_with("1 row")));
    });

    view.update_in(cx, |view, window, cx| view.run(slow.into(), window, cx));
    wait_until(cx, "the statement to reach the server", |cx| {
        view.read_with(cx, |view, _| view.running_statement.is_some())
    });
    destination.update_in(cx, |pane, window, cx| {
        pane.remove_item(view.entity_id(), false, false, window, cx);
    });
    let history = cx.update(|_, cx| QueryHistoryDb::global(cx));
    wait_until(cx, "the query to be cancelled", |_| {
        history
            .statements(&connection_id(None, "local"))
            .unwrap()
            .first()
            .is_some_and(|entry| entry.outcome == "cancelled")
    });
}

#[gpui::test]
async fn test_keys_without_vim_mode(cx: &mut TestAppContext) {
    cx.update(|cx| {
        AppState::test(cx);
        cx.bind_keys(
            settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .unwrap(),
        );
    });
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    cx.simulate_keystrokes("delete");
    assert_eq!(change_count(&results, cx), 1);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(change_count(&results, cx), 0);
    cx.simulate_keystrokes("ctrl-shift-z insert ctrl-d");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 3);
    cx.simulate_keystrokes("ctrl-shift-delete");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Discard");
    cx.run_until_parked();
    assert_eq!(change_count(&results, cx), 0);

    cx.simulate_keystrokes("delete ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(status(&results, cx), "Saved 1 change");
}
