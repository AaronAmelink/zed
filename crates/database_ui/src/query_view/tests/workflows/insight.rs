//! Parameters, referencing rows, table structure, comparing results and selection totals.

use database_client::ParameterType;

use super::*;
use crate::{
    CompareWithPinned, PinResults, ShowTableStructure, ToggleUnchangedRows,
    choice_picker::ChoicePicker, comparison_view::ComparisonView, parameter_modal::ParameterModal,
    structure_view::StructureView,
};

const SELECT_BY_PARAMETERS: &str = "SELECT * FROM users WHERE name = :name OR id = :id ORDER BY id";

fn latest_results(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<ResultsView> {
    results_views(workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap()
}

fn start(view: &Entity<QueryView>, statement: &str, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        view.run(statement.to_string(), window, cx)
    });
    cx.run_until_parked();
}

fn wait_for_modal(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Vec<(String, ParameterType)> {
    let modal = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<ParameterModal>(cx)
                .map(|modal| modal.read(cx).names_and_types())
        })
    };
    wait_until(cx, "the parameters", |cx| modal(cx).is_some());
    modal(cx).unwrap()
}

fn names_of(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Vec<String> {
    results.read_with(cx, |results, _| {
        results
            .rows
            .iter()
            .map(|row| row[1].clone().unwrap_or_default().to_string())
            .collect()
    })
}

#[gpui::test]
async fn test_binds_parameters(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;

    start(&view, SELECT_BY_PARAMETERS, cx);
    assert_eq!(
        wait_for_modal(&workspace, cx),
        [
            ("name".to_string(), ParameterType::Text),
            ("id".to_string(), ParameterType::Text),
        ]
    );
    cx.simulate_keystrokes("escape");
    wait_for_query(&view, cx).await;
    assert!(results_views(&workspace, cx).len() <= 1);
    view.read_with(cx, |view, _| {
        assert!(matches!(&view.status, Status::Finished(message) if message == "Not run"));
    });

    let count = results_views(&workspace, cx).len();
    start(&view, SELECT_BY_PARAMETERS, cx);
    wait_for_modal(&workspace, cx);
    cx.simulate_input("x' OR '1'='1");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("one");
    // Down changes the type to Number, which "one" isn't.
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(wait_for_modal(&workspace, cx)[1].1, ParameterType::Number);
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("1");
    cx.simulate_keystrokes("enter");
    wait_for_query(&view, cx).await;
    assert_eq!(results_views(&workspace, cx).len(), count + 1);
    let results = latest_results(&workspace, cx);
    assert_eq!(names_of(&results, cx), ["Bob"]);

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    run(&view, "UPDATE users SET name = 'Bo' WHERE id = 1", cx).await;
    cx.simulate_keystrokes("shift-r");
    wait_for_task(&results, cx);
    assert_eq!(names_of(&results, cx), ["Bo"]);

    cx.simulate_keystrokes("f");
    cx.run_until_parked();
    cx.simulate_input("name = 'Bo'");
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(names_of(&results, cx), ["Bo"]);

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("g g l");
    edit_cell("Bea", cx);
    cx.simulate_keystrokes("ctrl-s");
    wait_for_review(&workspace, cx);
    cx.simulate_keystrokes("enter");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);
    assert_eq!(names_of(&results, cx), ["Bea"]);

    let history = cx.update(|_, cx| QueryHistoryDb::global(cx));
    history.write(|_| ()).await;
    let statements = history
        .statements(&connection_id(None, "local"))
        .unwrap()
        .into_iter()
        .map(|entry| entry.statement)
        .collect::<Vec<_>>();
    assert!(
        statements
            .iter()
            .any(|statement| statement == SELECT_BY_PARAMETERS)
    );
    assert!(
        !statements
            .iter()
            .any(|statement| statement.contains("OR '1'")),
        "{statements:?}"
    );

    // The values and types come back the next time.
    start(&view, SELECT_BY_PARAMETERS, cx);
    assert_eq!(
        wait_for_modal(&workspace, cx),
        [
            ("name".to_string(), ParameterType::Text),
            ("id".to_string(), ParameterType::Number),
        ]
    );
    cx.simulate_keystrokes("escape");
    wait_for_query(&view, cx).await;
}

#[gpui::test]
async fn test_confirmation_shows_the_bound_statement_and_values(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_connection("", serde_json::json!({ "confirm_writes": true }), cx).await;
    view.update_in(cx, |view, window, cx| {
        view.run(
            "CREATE TABLE users (id INTEGER, name TEXT)".into(),
            window,
            cx,
        )
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Run");
    wait_for_query(&view, cx).await;

    start(&view, "DELETE FROM users WHERE name = :name", cx);
    wait_for_modal(&workspace, cx);
    assert!(!cx.has_pending_prompt());
    cx.simulate_input("Ada");
    cx.simulate_keystrokes("enter");
    wait_until(cx, "the confirmation", |cx| cx.has_pending_prompt());
    let (_, detail) = cx.pending_prompt().unwrap();
    assert!(
        detail.contains("DELETE FROM users WHERE name = ?") && detail.contains(":name = \"Ada\""),
        "{detail}"
    );
    cx.simulate_prompt_answer("Cancel");
    wait_for_query(&view, cx).await;
}

#[gpui::test]
async fn test_shows_referencing_rows(cx: &mut TestAppContext) {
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
    run(&view, "INSERT INTO posts VALUES (7, 1), (8, 1)", cx).await;
    let results = open_results(&view, &workspace, SELECT_USERS, cx).await;

    let count = results_views(&workspace, cx).len();
    cx.simulate_keystrokes("j g r");
    wait_until(cx, "the referencing rows", |cx| {
        results_views(&workspace, cx).len() == count + 1
    });
    let referencing = latest_results(&workspace, cx);
    referencing.read_with(cx, |referencing, _| assert_eq!(referencing.rows.len(), 2));

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("o enter shift-g g r");
    cx.run_until_parked();
    assert_eq!(
        status(&results, cx),
        "This row isn't saved yet, so no rows can reference it"
    );
    cx.simulate_keystrokes("u");

    run(
        &view,
        "CREATE TABLE likes (id INTEGER PRIMARY KEY, liker INTEGER REFERENCES users)",
        cx,
    )
    .await;
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("g g j g r");
    let picker = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<ChoicePicker>(cx).map(|picker| {
                let picker = picker.read(cx);
                (
                    picker.picker.read(cx).delegate.matched_labels(),
                    picker.picker.read(cx).delegate.details(),
                )
            })
        })
    };
    wait_until(cx, "the counts", |cx| {
        picker(cx).is_some_and(|(labels, details)| {
            !labels.is_empty() && details.iter().all(|detail| detail != "…")
        })
    });
    assert_eq!(
        picker(cx).unwrap(),
        (
            vec!["likes (liker)".to_string(), "posts (author)".to_string()],
            vec!["0 rows".to_string(), "2 rows".to_string()],
        )
    );
}

fn structure_view(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Option<Entity<StructureView>> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.active_item(cx)?.downcast::<StructureView>()
    })
}

fn wait_for_structure(
    workspace: &Entity<Workspace>,
    title: &str,
    cx: &mut VisualTestContext,
) -> Entity<StructureView> {
    wait_until(cx, title, |cx| {
        structure_view(workspace, cx).is_some_and(|view| {
            view.read_with(cx, |view, cx| {
                view.structure.is_some() && view.tab_content_text(0, cx) == title
            })
        })
    });
    structure_view(workspace, cx).unwrap()
}

#[gpui::test]
async fn test_shows_table_structure(cx: &mut TestAppContext) {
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
    open_results(&view, &workspace, "SELECT * FROM posts", cx).await;

    cx.simulate_keystrokes("g s");
    let posts = wait_for_structure(&workspace, "posts structure", cx);
    posts.read_with(cx, |posts, cx| {
        let structure = posts.structure.as_ref().unwrap().as_ref().unwrap();
        assert!(
            structure
                .sections
                .iter()
                .all(|section| section.rows.is_ok())
        );
        assert!(
            posts
                .definition
                .read(cx)
                .text(cx)
                .starts_with("CREATE TABLE posts")
        );
    });
    let section =
        |cx: &mut VisualTestContext| posts.read_with(cx, |posts, _| posts.cursor_section());
    assert_eq!(section(cx), Some(0));
    cx.simulate_keystrokes("j j");
    assert_eq!(section(cx), Some(1));
    cx.simulate_keystrokes("tab");
    assert_eq!(section(cx), Some(2));
    cx.simulate_keystrokes("shift-tab shift-tab");
    assert_eq!(section(cx), Some(0));
    cx.simulate_keystrokes("shift-g");
    assert_eq!(section(cx), Some(5));
    cx.simulate_keystrokes("g g tab tab");
    posts.read_with(cx, |posts, _| {
        assert_eq!(
            posts.cursor_target(),
            Some(["users".to_string()].as_slice())
        );
    });
    cx.simulate_keystrokes("enter");
    let users = wait_for_structure(&workspace, "users structure", cx);
    cx.simulate_keystrokes("q");
    cx.run_until_parked();
    assert!(workspace.read_with(cx, |workspace, _| {
        workspace.pane_for_item_id(users.entity_id()).is_none()
    }));

    // Without a table to go by, one is picked.
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&view, true, true, window, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.dispatch_action(Box::new(ShowTableStructure), cx));
    wait_until(cx, "the tables", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<ChoicePicker>(cx)
                .is_some_and(|picker| {
                    !picker
                        .read(cx)
                        .picker
                        .read(cx)
                        .delegate
                        .matched_labels()
                        .is_empty()
                })
        })
    });
    cx.simulate_input("users");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    wait_for_structure(&workspace, "users structure", cx);

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<DatabasePanel>(window, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("l");
    wait_until(cx, "the tables", |cx| {
        cx.debug_bounds("database-entry-2").is_some()
    });
    cx.simulate_keystrokes("j g s");
    wait_for_structure(&workspace, "posts structure", cx);
}

#[gpui::test]
async fn test_compares_with_pinned_results(cx: &mut TestAppContext) {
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

    let dispatch = |action: Box<dyn gpui::Action>, cx: &mut VisualTestContext| {
        cx.update(|window, cx| window.dispatch_action(action, cx));
        cx.run_until_parked();
    };
    dispatch(Box::new(CompareWithPinned), cx);
    assert_eq!(status(&results, cx), "Pin results of this connection first");

    wait_until(cx, "the primary key", |cx| {
        results.read_with(cx, |results, _| !results.primary_key.is_empty())
    });
    dispatch(Box::new(PinResults), cx);
    assert_eq!(status(&results, cx), "Pinned these results");
    dispatch(Box::new(PinResults), cx);
    assert_eq!(status(&results, cx), "Unpinned");
    dispatch(Box::new(PinResults), cx);

    run(&view, "UPDATE users SET name = 'Bo' WHERE id = 1", cx).await;
    run(&view, "INSERT INTO users VALUES (2, 'Cy')", cx).await;
    let changed = open_results(&view, &workspace, SELECT_USERS, cx).await;
    wait_until(cx, "the primary key", |cx| {
        changed.read_with(cx, |results, _| !results.primary_key.is_empty())
    });
    dispatch(Box::new(CompareWithPinned), cx);
    let comparison = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_item(cx)?.downcast::<ComparisonView>()
        })
    };
    wait_until(cx, "the comparison", |cx| {
        comparison(cx).is_some_and(|view| view.read_with(cx, |view, _| view.comparison.is_some()))
    });
    let comparison = comparison(cx).unwrap();
    let shown_rows = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        comparison.read_with(cx, |view, cx| view.table.read(cx).visible_rows().len())
    };
    comparison.read_with(cx, |view, cx| {
        assert_eq!(view.tab_content_text(0, cx), "local comparison");
        assert_eq!(
            view.comparison.as_ref().unwrap().summary(),
            "1 added · 0 removed · 1 changed · 1 unchanged"
        );
    });
    assert_eq!(shown_rows(cx), 2);
    dispatch(Box::new(ToggleUnchangedRows), cx);
    assert_eq!(shown_rows(cx), 3);
}

#[gpui::test]
async fn test_totals_the_selection(cx: &mut TestAppContext) {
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
    let totals = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        results.read_with(cx, |results, _| {
            results
                .selection_totals
                .as_ref()
                .map(|totals| totals.label.clone())
        })
    };

    assert_eq!(totals(cx), None);
    cx.simulate_keystrokes("v j");
    assert_eq!(totals(cx).as_deref(), Some("2 cells · sum 1 · avg 0.5"));
    cx.simulate_keystrokes("l");
    assert_eq!(totals(cx).as_deref(), Some("4 cells"));
    cx.simulate_keystrokes("escape");
    assert_eq!(totals(cx), None);
}
