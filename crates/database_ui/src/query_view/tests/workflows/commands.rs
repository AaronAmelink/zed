//! Query tabs, the command palette, pickers, filtering, plans, values and the panel's menus.

use command_palette::CommandPalette;
use gpui::{Modifiers, MouseButton};
use search::BufferSearchBar;

use super::*;
use crate::{
    DiscardChanges, DuplicateRow, ExplainQuery, FilterRows, NewQuery, NewRow, OpenQuery,
    OpenSavedQuery, OpenTable, RefreshResults, SaveChanges, ViewCell, choice_picker::ChoicePicker,
    value_viewer::ValueViewer,
};

fn query_titles(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    let mut titles = workspace.read_with(cx, |workspace, cx| {
        workspace
            .items_of_type::<QueryView>(cx)
            .map(|view| view.read(cx).title().to_string())
            .collect::<Vec<_>>()
    });
    titles.sort();
    titles
}

fn active_query(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Option<Entity<QueryView>> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.active_item(cx)?.downcast::<QueryView>()
    })
}

fn text_of(view: &Entity<QueryView>, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| view.editor.read(cx).text(cx))
}

/// Dispatches a command and waits for the query tab that it opens or activates.
fn open_with(
    workspace: &Entity<Workspace>,
    action: Box<dyn gpui::Action>,
    title: &str,
    cx: &mut VisualTestContext,
) -> Entity<QueryView> {
    cx.update(|window, cx| window.dispatch_action(action, cx));
    wait_for_tab(workspace, title, cx)
}

fn wait_for_tab(
    workspace: &Entity<Workspace>,
    title: &str,
    cx: &mut VisualTestContext,
) -> Entity<QueryView> {
    wait_until(cx, title, |cx| {
        active_query(workspace, cx)
            .is_some_and(|view| view.read_with(cx, |view, _| view.title() == title))
    });
    active_query(workspace, cx).unwrap()
}

fn close<T: Item>(workspace: &Entity<Workspace>, item: &Entity<T>, cx: &mut VisualTestContext) {
    let pane = pane_of(workspace, item, cx);
    pane.update_in(cx, |pane, window, cx| {
        pane.remove_item(item.entity_id(), false, false, window, cx);
    });
    cx.run_until_parked();
}

fn picker_labels(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_modal::<ChoicePicker>(cx)
            .map(|picker| picker.read(cx).picker.read(cx).delegate.matched_labels())
            .unwrap_or_default()
    })
}

fn wait_for_picker(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    wait_until(cx, "the choices", |cx| {
        !picker_labels(workspace, cx).is_empty()
    });
    picker_labels(workspace, cx)
}

fn focus<T: Item>(workspace: &Entity<Workspace>, item: &Entity<T>, cx: &mut VisualTestContext) {
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(item, true, true, window, cx);
    });
    cx.run_until_parked();
}

fn click(selector: &'static str, button: MouseButton, cx: &mut VisualTestContext) {
    cx.run_until_parked();
    let position = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is not shown"))
        .center();
    cx.simulate_mouse_down(position, button, Modifiers::default());
    cx.simulate_mouse_up(position, button, Modifiers::default());
    cx.run_until_parked();
}

fn viewer(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<(String, String)> {
    workspace.read_with(cx, |workspace, cx| {
        let viewer = workspace.active_modal::<ValueViewer>(cx)?;
        let viewer = viewer.read(cx);
        Some((viewer.title.to_string(), viewer.editor.read(cx).text(cx)))
    })
}

#[gpui::test]
async fn test_new_queries_take_the_lowest_free_number(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());

    let second = open_with(&workspace, NewQuery.boxed_clone(), "local 2", cx);
    assert_eq!(text_of(&second, cx), "");
    cx.simulate_keystrokes("ctrl-alt-n");
    let third = wait_for_tab(&workspace, "local 3", cx);
    assert_eq!(
        query_titles(&workspace, cx),
        ["local", "local 2", "local 3"]
    );

    // A number whose tab was closed without saving is free again.
    close(&workspace, &second, cx);
    let second = open_with(&workspace, NewQuery.boxed_clone(), "local 2", cx);

    // A saved query keeps its number.
    let save = third.update_in(cx, |view, window, cx| {
        view.editor
            .update(cx, |editor, cx| editor.set_text("SELECT 3;", window, cx));
        view.save(SaveOptions::default(), project.clone(), window, cx)
    });
    save.await.unwrap();
    close(&workspace, &third, cx);
    open_with(&workspace, NewQuery.boxed_clone(), "local 4", cx);

    // The first number is taken while its tab is open, and after that if its file has text.
    close(&workspace, &view, cx);
    let first = open_with(&workspace, NewQuery.boxed_clone(), "local", cx);
    close(&workspace, &first, cx);
    let first = open_with(&workspace, OpenQuery.boxed_clone(), "local", cx);
    focus(&workspace, &second, cx);
    assert_eq!(
        open_with(&workspace, OpenQuery.boxed_clone(), "local", cx),
        first
    );

    cx.update(|window, cx| window.dispatch_action(OpenSavedQuery.boxed_clone(), cx));
    assert_eq!(wait_for_picker(&workspace, cx), ["3  SELECT 3;"]);
    cx.simulate_keystrokes("enter");
    let third = wait_for_tab(&workspace, "local 3", cx);
    assert_eq!(text_of(&third, cx), "SELECT 3;");
}

#[gpui::test]
async fn test_opens_tables_in_the_last_used_query_tab(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    run(&view, "CREATE VIEW adults AS SELECT * FROM users", cx).await;
    let second = open_with(&workspace, NewQuery.boxed_clone(), "local 2", cx);
    focus(&workspace, &view, cx);
    focus(&workspace, &second, cx);

    cx.update(|window, cx| window.dispatch_action(OpenTable.boxed_clone(), cx));
    assert_eq!(wait_for_picker(&workspace, cx), ["adults", "users"]);
    cx.simulate_input("use");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    wait_until(cx, "the preview", |cx| {
        !results_views(&workspace, cx).is_empty()
    });
    assert_eq!(text_of(&second, cx), "SELECT * FROM \"users\" LIMIT 100;\n");
    assert_eq!(text_of(&view, cx), "");
}

#[gpui::test]
async fn test_runs_commands_from_the_palette(cx: &mut TestAppContext) {
    init_vim(cx);
    cx.update(search::init);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let pane = pane_of(&workspace, &view, cx);
    let search_bar = pane.update_in(cx, |pane, window, cx| {
        let search_bar = cx.new(|cx| BufferSearchBar::new(None, window, cx));
        pane.toolbar().update(cx, |toolbar, cx| {
            toolbar.add_item(search_bar.clone(), window, cx)
        });
        search_bar
    });
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    let results_actions = [
        FilterRows.boxed_clone(),
        ViewCell.boxed_clone(),
        SaveChanges.boxed_clone(),
        NewRow.boxed_clone(),
        DuplicateRow.boxed_clone(),
        DiscardChanges.boxed_clone(),
        RefreshResults.boxed_clone(),
        NewQuery.boxed_clone(),
        OpenTable.boxed_clone(),
    ];
    let assert_available = |cx: &mut VisualTestContext| {
        let available = cx.update(|window, cx| {
            window
                .available_actions(cx)
                .iter()
                .map(|action| action.name())
                .collect::<Vec<_>>()
        });
        for action in &results_actions {
            assert!(available.contains(&action.name()), "{}", action.name());
        }
    };
    assert_available(cx);
    // From the search bar, the focus is in the pane but not in the results.
    cx.simulate_keystrokes("/");
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(search_bar.focus_handle(cx).contains_focused(window, cx));
    });
    assert_available(cx);
    cx.update(|window, cx| window.dispatch_action(NewRow.boxed_clone(), cx));
    cx.run_until_parked();
    assert_eq!(change_count(&results, cx), 1);
    focus(&workspace, &results, cx);
    cx.simulate_keystrokes("escape u");

    for (tab, expected) in [("results", "local 2"), ("query", "local 3")] {
        if tab == "results" {
            focus(&workspace, &results, cx);
        } else {
            focus(&workspace, &view, cx);
        }
        cx.simulate_keystrokes(":");
        cx.simulate_input("database new query");
        wait_until(cx, "the palette", |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<CommandPalette>(cx).is_some()
            })
        });
        cx.simulate_keystrokes("enter");
        wait_for_tab(&workspace, expected, cx);
    }
}

#[gpui::test]
async fn test_commands_work_from_a_plain_editor(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        fs,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    close(&workspace, &view, cx);
    let editor = workspace.update_in(cx, |workspace, window, cx| {
        let editor = cx.new(|cx| {
            let buffer = cx.new(|cx| Buffer::local("", cx));
            Editor::for_buffer(buffer, None, window, cx)
        });
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        editor
    });
    cx.run_until_parked();

    cx.simulate_keystrokes(":");
    cx.simulate_input("database new query");
    wait_until(cx, "the palette", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<CommandPalette>(cx).is_some()
        })
    });
    cx.simulate_keystrokes("enter");
    let query = wait_for_tab(&workspace, "local", cx);
    close(&workspace, &query, cx);

    let connections = serde_json::json!({ "connections": [
        { "name": "local", "url": "sqlite::memory:" },
        { "name": "files", "url": "s3://bucket" },
        { "name": "other", "url": "sqlite::memory:" },
    ] });
    fs.insert_file(
        paths::config_dir().join("databases.json"),
        connections.to_string().into_bytes(),
    )
    .await;
    cx.run_until_parked();
    focus(&workspace, &editor, cx);
    cx.update(|window, cx| window.dispatch_action(NewQuery.boxed_clone(), cx));
    assert_eq!(wait_for_picker(&workspace, cx), ["local", "other"]);
    cx.simulate_input("oth");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    wait_for_tab(&workspace, "other", cx);
}

#[gpui::test]
async fn test_filters_rows_on_the_server(cx: &mut TestAppContext) {
    let (test, results) = super::table::setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;

    cx.simulate_keystrokes("f");
    cx.simulate_input("id > 0");
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx), ["1\tBob"]);

    // Editing and saving work on filtered rows, and a refresh keeps the filter.
    cx.simulate_keystrokes("g g l");
    edit_cell("Eve", cx);
    cx.simulate_keystrokes(": w enter");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    cx.simulate_keystrokes("shift-r");
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx), ["1\tEve"]);

    // A condition that the server rejects leaves the rows and the filter as they were.
    cx.simulate_keystrokes("f");
    cx.simulate_input("missing = 1");
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert!(status(&results, cx).contains("missing"));
    assert_eq!(shown(&results, cx), ["1\tEve"]);

    cx.simulate_keystrokes("f");
    cx.simulate_input("1 = 1; DELETE FROM users");
    cx.simulate_keystrokes("enter");
    assert!(status(&results, cx).contains(';'));
    cx.simulate_keystrokes("escape");
    results.update_in(cx, |results, window, cx| {
        assert!(results.table.focus_handle(cx).is_focused(window));
    });

    edit_cell("Zed", cx);
    assert_eq!(change_count(&results, cx), 1);
    click("results-filter-remove", MouseButton::Left, cx);
    cx.simulate_prompt_answer("Cancel");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 1);
    click("results-filter-remove", MouseButton::Left, cx);
    cx.simulate_prompt_answer("Filter");
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx), ["0\tAda", "1\tEve"]);
    assert_eq!(change_count(&results, cx), 0);
    assert!(cx.debug_bounds("results-filter-chip").is_none());

    click("results-toolbar-filter", MouseButton::Left, cx);
    results.read_with(cx, |results, _| assert!(results.filter_input.is_some()));
    cx.simulate_keystrokes("escape");
    click("results-toolbar-new-query", MouseButton::Left, cx);
    wait_for_tab(&workspace, "local 2", cx);
    focus(&workspace, &results, cx);
    cx.simulate_keystrokes("g n");
    wait_for_tab(&workspace, "local 3", cx);

    let count = open_results(&view, &workspace, "SELECT count(*) FROM users", cx).await;
    cx.simulate_keystrokes("f");
    assert!(status(&count, cx).contains("can be filtered"));
}

#[gpui::test]
async fn test_explains_without_running(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_connection("", serde_json::json!({ "confirm_writes": true }), cx).await;
    for statement in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY)",
        "INSERT INTO users VALUES (1)",
    ] {
        view.update_in(cx, |view, window, cx| {
            view.run(statement.into(), window, cx)
        });
        cx.simulate_prompt_answer("Run");
        wait_for_query(&view, cx).await;
    }
    view.update_in(cx, |view, window, cx| {
        view.insert_statement("DELETE FROM users WHERE id > 0", window, cx);
    });
    cx.update(|window, cx| window.dispatch_action(ExplainQuery.boxed_clone(), cx));
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    wait_for_query(&view, cx).await;
    let results = results_views(&workspace, cx).remove(0);
    results.read_with(cx, |results, cx| {
        assert_eq!(results.tab_content_text(0, cx), "local plan");
        assert!(!results.has_editable_rows);
    });
    view.update_in(cx, |view, window, cx| {
        view.run("SELECT count(*) FROM users".into(), window, cx);
    });
    wait_for_query(&view, cx).await;
    let counted = results_views(&workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap();
    counted.read_with(cx, |results, _| {
        assert_eq!(results.rows[0][0].as_deref(), Some("1"));
    });
}

#[gpui::test]
async fn test_views_whole_values(cx: &mut TestAppContext) {
    let statement = "SELECT id, name, '{\"a\":[1,2]}' AS tags FROM users ORDER BY id";
    let (test, results) = super::table::setup_users(statement, cx).await;
    let QueryViewTest {
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;

    cx.simulate_keystrokes("l shift-k");
    wait_until(cx, "the value", |cx| viewer(&workspace, cx).is_some());
    assert_eq!(
        viewer(&workspace, cx),
        Some(("name (TEXT)".into(), "Ada".into()))
    );
    // Vim copies from the read-only text.
    cx.simulate_keystrokes("y y");
    assert_eq!(copied(cx).trim_end(), "Ada");
    cx.simulate_keystrokes("q");
    assert_eq!(viewer(&workspace, cx), None);

    cx.simulate_keystrokes("l shift-k");
    wait_until(cx, "the value", |cx| viewer(&workspace, cx).is_some());
    let (_, text) = viewer(&workspace, cx).unwrap();
    assert_eq!(text, "{\n  \"a\": [\n    1,\n    2\n  ]\n}");
    cx.simulate_keystrokes("x escape");
    assert_eq!(viewer(&workspace, cx), None);
    results.update_in(cx, |results, window, cx| {
        assert!(results.table.focus_handle(cx).is_focused(window));
    });
}

#[gpui::test]
async fn test_panel_keys_and_menus(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<DatabasePanel>(window, cx);
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("n");
    wait_for_tab(&workspace, "local 2", cx);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<DatabasePanel>(window, cx);
    });
    cx.simulate_keystrokes("/");
    assert_eq!(wait_for_picker(&workspace, cx), ["users"]);
    cx.simulate_keystrokes("escape");

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<DatabasePanel>(window, cx);
    });
    cx.simulate_keystrokes("l");
    wait_until(cx, "the tables", |cx| {
        cx.debug_bounds("database-entry-1").is_some() && cx.debug_bounds("MENU_ITEM-Open").is_none()
    });
    wait_until(cx, "the loaded tables", |cx| {
        click("database-entry-1", MouseButton::Right, cx);
        cx.debug_bounds("MENU_ITEM-Copy Qualified Name").is_some()
    });
    click("MENU_ITEM-Copy Qualified Name", MouseButton::Left, cx);
    assert_eq!(copied(cx), "\"users\"");
    click("database-entry-1", MouseButton::Right, cx);
    click("MENU_ITEM-New Query With SELECT", MouseButton::Left, cx);
    let third = wait_for_tab(&workspace, "local 3", cx);
    assert_eq!(text_of(&third, cx), "SELECT * FROM \"users\" LIMIT 100;");
    third.read_with(cx, |view, _| assert!(view.query_task.is_none()));
    assert!(results_views(&workspace, cx).is_empty());

    click("database-entry-0", MouseButton::Right, cx);
    click("MENU_ITEM-Remove Connection…", MouseButton::Left, cx);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    click("database-entry-0", MouseButton::Right, cx);
    click("MENU_ITEM-Disconnect", MouseButton::Left, cx);
    assert!(cx.debug_bounds("database-entry-1").is_none());
    click("database-entry-0", MouseButton::Right, cx);
    assert!(cx.debug_bounds("MENU_ITEM-Disconnect").is_none());
    click("MENU_ITEM-Remove Connection…", MouseButton::Left, cx);
    cx.simulate_prompt_answer("Remove");
    wait_until(cx, "the connection to go", |cx| {
        cx.debug_bounds("database-entry-0").is_none()
    });
}
