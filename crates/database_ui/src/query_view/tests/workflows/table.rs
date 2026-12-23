//! The results table: keys, mouse, editing in cells and where results open.

use database_client::ColumnDetails;
use gpui::{
    Bounds, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, UpdateGlobal as _,
    point, px, size,
};
use settings::{DatabaseSettingsContent, ResultsLocation, SettingsStore};
use tabular_data_preview::TableView;

use super::*;

fn set_results_location(location: ResultsLocation, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.database = Some(DatabaseSettingsContent {
                    results_location: Some(location),
                });
            });
        });
    });
    cx.run_until_parked();
}

fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.run_until_parked();
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is not shown"))
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    let position = bounds(selector, cx).center();
    cx.simulate_click(position, Modifiers::default());
    cx.run_until_parked();
}

fn right_click(selector: &'static str, cx: &mut VisualTestContext) {
    let position = bounds(selector, cx).center();
    cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
}

fn double_click(position: Point<Pixels>, cx: &mut VisualTestContext) {
    for click_count in 1..=2 {
        cx.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count,
        });
    }
    cx.run_until_parked();
}

fn drag(from: Point<Pixels>, to: Point<Pixels>, cx: &mut VisualTestContext) {
    cx.simulate_mouse_move(from, None, Modifiers::default());
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
    let halfway = point((from.x + to.x) / 2., (from.y + to.y) / 2.);
    for position in [halfway, to, to] {
        cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    }
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
}

fn table_of(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Entity<TableView> {
    results.read_with(cx, |results, _| results.table.clone())
}

fn widths(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Vec<Pixels> {
    cx.run_until_parked();
    let table = table_of(results, cx);
    let columns = results.read_with(cx, |results, _| results.columns.len());
    cx.update(|window, cx| {
        (0..columns)
            .map(|column| table.read(cx).column_width(column, window, cx))
            .collect()
    })
}

/// A dragged divider is snapped to whole pixels.
#[track_caller]
fn assert_width(width: Pixels, expected: Pixels) {
    assert!((width - expected).abs() < px(1.), "{width} != {expected}");
}

fn rems(count: f32, cx: &mut VisualTestContext) -> Pixels {
    cx.update(|window, _| window.rem_size() * count)
}

fn focused_cell(
    results: &Entity<ResultsView>,
    cx: &mut VisualTestContext,
) -> Option<(usize, usize)> {
    results.read_with(cx, |results, cx| results.table.read(cx).focused_cell())
}

fn selection_size(
    results: &Entity<ResultsView>,
    cx: &mut VisualTestContext,
) -> Option<(usize, usize)> {
    results.read_with(cx, |results, cx| results.table.read(cx).selection_size())
}

fn is_editing(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> bool {
    cx.run_until_parked();
    let is_editing = results.read_with(cx, |results, _| results.cell_input.is_some());
    assert_eq!(cx.debug_bounds("table-embedded-cell").is_some(), is_editing);
    is_editing
}

fn assert_table_focused(results: &Entity<ResultsView>, cx: &mut VisualTestContext) {
    cx.run_until_parked();
    results.update_in(cx, |results, window, cx| {
        assert!(results.table.focus_handle(cx).is_focused(window));
    });
}

fn value(
    results: &Entity<ResultsView>,
    row: usize,
    column: usize,
    cx: &mut VisualTestContext,
) -> Option<Option<String>> {
    results.read_with(cx, |results, _| results.staged.value(row, column).cloned())
}

fn text(text: &str) -> Option<Option<String>> {
    Some(Some(text.to_string()))
}

fn active_item(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> EntityId {
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| pane.active_item().unwrap().item_id())
}

/// Opens the results of `statement` on a table of two users.
pub(super) async fn setup_users<'a>(
    statement: &str,
    cx: &'a mut TestAppContext,
) -> (QueryViewTest<'a>, Entity<ResultsView>) {
    init_vim(cx);
    let test = setup_query_view("", cx).await;
    create_users(&test.view, test.cx).await;
    let results = open_results(&test.view, &test.workspace, statement, test.cx).await;
    wait_until(test.cx, "the column details", |cx| {
        results.read_with(cx, |results, _| {
            !results.has_editable_rows || !results.column_details.is_empty()
        })
    });
    (test, results)
}

#[gpui::test]
async fn test_leaves_the_table_with_tab_and_pane_keys(cx: &mut TestAppContext) {
    let (test, first) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;
    let second = open_results(&view, &workspace, SELECT_USERS, cx).await;
    let pane = pane_of(&workspace, &view, cx);

    assert_table_focused(&second, cx);
    cx.simulate_keystrokes("shift-h");
    assert_eq!(active_item(&pane, cx), first.entity_id());
    assert_table_focused(&first, cx);
    assert_eq!(focused_cell(&first, cx), Some((0, 0)));
    cx.simulate_keystrokes("v shift-l");
    assert_eq!(active_item(&pane, cx), second.entity_id());
    assert_table_focused(&second, cx);

    let other = workspace.update_in(cx, |workspace, window, cx| {
        let other = workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx);
        let item = cx.new(workspace::item::test::TestItem::new);
        workspace.add_item(
            other.clone(),
            Box::new(item),
            None,
            false,
            false,
            window,
            cx,
        );
        window.focus(&second.focus_handle(cx), cx);
        other
    });
    let assert_active = |expected: &Entity<Pane>, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.active_pane(), expected);
        });
    };
    assert_table_focused(&second, cx);
    cx.simulate_keystrokes("ctrl-l");
    assert_active(&other, cx);
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&second, true, true, window, cx);
    });
    assert_table_focused(&second, cx);
    cx.simulate_keystrokes("v ctrl-l");
    assert_active(&other, cx);

    workspace.update_in(cx, |workspace, window, cx| {
        let below = workspace.split_pane(pane.clone(), SplitDirection::Down, window, cx);
        let item = cx.new(workspace::item::test::TestItem::new);
        workspace.add_item(below, Box::new(item), None, false, false, window, cx);
        workspace.activate_item(&second, true, true, window, cx);
    });
    assert_table_focused(&second, cx);
    cx.simulate_keystrokes("ctrl-j");
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, _| {
        assert_ne!(workspace.active_pane(), &pane);
    });
}

#[gpui::test]
async fn test_resizes_columns_with_the_mouse_and_keys(cx: &mut TestAppContext) {
    let statement = "SELECT id, name, printf('%.*c', 400, 'x') AS long, name AS extra FROM users";
    let (test, results) = setup_users(statement, cx).await;
    let QueryViewTest {
        cx,
        directory: _directory,
        ..
    } = test;

    let initial = widths(&results, cx);
    assert_width(initial[0], rems(5., cx));
    assert_width(initial[2], rems(25., cx));

    // Dividers are numbered by the grid's columns, of which the first holds the row numbers.
    let header = bounds("column-divider-header-1", cx);
    assert_eq!(header.size.width, px(20.));
    let selected = focused_cell(&results, cx);
    let start = point(header.center().x + px(8.), header.center().y);
    drag(start, point(start.x + px(60.), start.y), cx);
    assert_width(widths(&results, cx)[0], initial[0] + px(60.));
    assert_eq!(focused_cell(&results, cx), selected);
    assert_eq!(selection_size(&results, cx), Some((1, 1)));

    let body = bounds("column-divider-body-1", cx);
    let start = point(body.center().x, body.origin.y + px(5.));
    cx.simulate_mouse_move(start, None, Modifiers::default());
    assert_eq!(bounds("column-highlight-body-1", cx).size.width, px(2.));
    assert_eq!(bounds("column-highlight-header-1", cx).size.width, px(2.));
    drag(start, point(start.x - px(30.), start.y + px(20.)), cx);
    assert_width(widths(&results, cx)[0], initial[0] + px(30.));
    assert_eq!(selection_size(&results, cx), Some((1, 1)));

    let header = bounds("column-divider-header-1", cx);
    drag(header.center(), point(px(0.), header.center().y), cx);
    assert_width(widths(&results, cx)[0], rems(3., cx));

    let fitted = initial[2];
    double_click(bounds("column-divider-header-3", cx).center(), cx);
    assert!(widths(&results, cx)[2] > fitted);
    assert!(widths(&results, cx)[2] <= rems(40., cx));

    // Scrolled to the right, the dividers and the drag still agree.
    cx.simulate_resize(size(px(700.), px(600.)));
    let unscrolled = bounds("column-divider-header-3", cx);
    // The last column stays off screen, so shrinking one doesn't also move the scroll position.
    cx.simulate_keystrokes("g g 0 l l");
    let before = widths(&results, cx)[2];
    let header = bounds("column-divider-header-3", cx);
    assert!(header.origin.x < unscrolled.origin.x);
    drag(
        header.center(),
        point(header.center().x - px(40.), header.center().y),
        cx,
    );
    assert_width(widths(&results, cx)[2], before - px(40.));

    // Scrolled to the very end, the divider still follows the pointer.
    cx.simulate_keystrokes("l");
    let before = widths(&results, cx)[2];
    let header = bounds("column-divider-header-3", cx);
    let to = point(header.center().x - px(40.), header.center().y);
    cx.simulate_mouse_move(header.center(), None, Modifiers::default());
    cx.simulate_mouse_down(header.center(), MouseButton::Left, Modifiers::default());
    for position in [point(to.x + px(20.), to.y), to, to] {
        cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    }
    assert_width(widths(&results, cx)[2], before - px(40.));
    assert_width(bounds("column-divider-header-3", cx).center().x, to.x);
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert_width(widths(&results, cx)[2], before - px(40.));

    cx.simulate_keystrokes("g g 0");
    let narrow = widths(&results, cx)[0];
    cx.simulate_keystrokes(">");
    assert_width(widths(&results, cx)[0], narrow + rems(4., cx));
    cx.simulate_keystrokes("<");
    assert_width(widths(&results, cx)[0], narrow);
    cx.simulate_keystrokes("=");
    let fit = widths(&results, cx)[0];
    assert!(fit >= rems(3., cx) && fit < rems(10., cx));
    cx.simulate_keystrokes(">");
    let widened = widths(&results, cx);

    // Widths stay through staged edits, sorting and refreshing.
    cx.simulate_keystrokes("l enter");
    cx.simulate_input("Eve");
    cx.simulate_keystrokes("enter");
    assert_eq!(widths(&results, cx), widened);
    cx.simulate_keystrokes("u");
    results.update(cx, |results, cx| {
        results
            .table
            .update(cx, |table, cx| table.sort_descending(0, cx));
    });
    assert_eq!(widths(&results, cx), widened);
    cx.simulate_keystrokes("shift-r");
    wait_for_task(&results, cx);
    assert_eq!(widths(&results, cx), widened);

    cx.simulate_keystrokes("g =");
    assert_ne!(widths(&results, cx), widened);
}

#[gpui::test]
async fn test_edits_cells_in_place(cx: &mut TestAppContext) {
    let statement = "SELECT id, upper(name) AS shout, name FROM users ORDER BY id";
    let (test, results) = setup_users(statement, cx).await;
    let QueryViewTest {
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;

    cx.simulate_keystrokes("l l i");
    assert!(is_editing(&results, cx));
    cx.simulate_input("Lady ");
    cx.simulate_keystrokes("enter");
    assert!(!is_editing(&results, cx));
    assert_table_focused(&results, cx);
    assert_eq!(value(&results, 0, 2, cx), text("Lady Ada"));
    assert_eq!(focused_cell(&results, cx), Some((0, 2)));
    cx.simulate_keystrokes("u");
    assert_eq!(value(&results, 0, 2, cx), None);

    cx.simulate_keystrokes("a");
    cx.simulate_input("!");
    // In vim mode escape keeps what was typed, like leaving insert mode.
    cx.simulate_keystrokes("escape");
    assert_eq!(value(&results, 0, 2, cx), text("Ada!"));
    cx.simulate_keystrokes("u enter");
    cx.simulate_input("typed");
    cx.simulate_keystrokes("ctrl-c");
    assert!(!is_editing(&results, cx));
    assert_eq!(value(&results, 0, 2, cx), None);

    cx.simulate_keystrokes("enter enter");
    assert_eq!(change_count(&results, cx), 0);

    // The computed column is skipped, onto the next row and back.
    cx.simulate_keystrokes("g g 0 enter");
    cx.simulate_input("10");
    cx.simulate_keystrokes("tab");
    assert_eq!(value(&results, 0, 0, cx), text("10"));
    assert_eq!(focused_cell(&results, cx), Some((0, 2)));
    assert!(is_editing(&results, cx));
    cx.simulate_keystrokes("tab");
    assert_eq!(focused_cell(&results, cx), Some((1, 0)));
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(focused_cell(&results, cx), Some((0, 2)));
    cx.simulate_keystrokes("tab tab tab");
    assert_eq!(focused_cell(&results, cx), Some((1, 2)));
    assert!(!is_editing(&results, cx));
    assert_eq!(change_count(&results, cx), 1);
    cx.simulate_keystrokes("u");

    // Clicking another cell stages what was typed and selects that cell.
    cx.simulate_keystrokes("g g 0 l l enter");
    cx.simulate_input("Grace");
    click("table-cell-1-0", cx);
    assert!(!is_editing(&results, cx));
    assert_eq!(value(&results, 0, 2, cx), text("Grace"));
    assert_eq!(focused_cell(&results, cx), Some((1, 0)));
    assert_table_focused(&results, cx);
    cx.simulate_keystrokes("u");

    double_click(bounds("table-cell-1-2", cx).center(), cx);
    assert!(is_editing(&results, cx));
    cx.simulate_input("Rob");
    cx.simulate_keystrokes("ctrl-shift-delete");
    assert_eq!(value(&results, 1, 2, cx), Some(None));
    cx.simulate_keystrokes("u");

    cx.update(|window, cx| window.dispatch_action(Box::new(crate::ReplaceCell), cx));
    assert!(is_editing(&results, cx));
    cx.simulate_keystrokes("enter");
    assert_eq!(change_count(&results, cx), 0);

    // A column that is too narrow to type in is widened only while editing.
    let narrow = widths(&results, cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(widths(&results, cx)[2], rems(10., cx));
    cx.simulate_keystrokes("enter");
    assert_eq!(widths(&results, cx), narrow);

    cx.simulate_keystrokes("g i");
    wait_until(cx, "the cell editor", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<CellEditor>(cx).is_some()
        })
    });
    cx.simulate_keystrokes("escape escape");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);

    cx.simulate_keystrokes("g g 0 enter");
    assert!(is_editing(&results, cx));
    cx.simulate_keystrokes("enter g g 0 shift-enter");
    wait_until(cx, "the cell editor", |cx| {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<CellEditor>(cx).is_some()
        })
    });
}

#[gpui::test]
async fn test_long_values_and_line_breaks_are_edited_in_a_window(cx: &mut TestAppContext) {
    let statement = "SELECT * FROM users ORDER BY id";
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
        "UPDATE users SET name = CASE id WHEN 0 THEN 'a' || char(10) || 'b' \
         ELSE printf('%.*c', 501, 'x') END WHERE id >= 0",
        cx,
    )
    .await;
    let results = open_results(&view, &workspace, statement, cx).await;

    for keys in ["g g 0 l enter", "j i"] {
        cx.simulate_keystrokes(keys);
        wait_until(cx, "the cell editor", |cx| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<CellEditor>(cx).is_some()
            })
        });
        assert!(!is_editing(&results, cx));
        cx.simulate_keystrokes("escape");
        wait_for_task(&results, cx);
    }
}

#[gpui::test]
async fn test_refuses_to_edit_in_place_what_cannot_be_edited(cx: &mut TestAppContext) {
    let (test, results) = setup_users("SELECT DISTINCT name FROM users", cx).await;
    let QueryViewTest {
        cx,
        directory: _directory,
        ..
    } = test;
    double_click(bounds("table-cell-0-0", cx).center(), cx);
    assert!(!is_editing(&results, cx));
    assert!(
        status(&results, cx).contains("can't edit this cell"),
        "{}",
        status(&results, cx)
    );
    assert!(cx.debug_bounds("results-new-row-line").is_none());
}

#[gpui::test]
async fn test_chooses_from_a_dropdown(cx: &mut TestAppContext) {
    let (test, results) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        cx,
        directory: _directory,
        ..
    } = test;
    // SQLite has no types with a fixed set of values, so the catalog's answer is made up.
    results.update(cx, |results, _| {
        results.column_details[1] = Some(ColumnDetails {
            type_name: "mood".into(),
            is_nullable: true,
            is_primary_key: false,
            choices: Some(vec!["Ada".into(), "Bob".into(), "Cy".into()]),
        });
    });

    // The current value is preselected.
    cx.simulate_keystrokes("j l enter");
    assert!(is_editing(&results, cx));
    cx.simulate_keystrokes("down enter");
    assert!(!is_editing(&results, cx));
    assert_eq!(value(&results, 1, 1, cx), text("Cy"));
    assert_table_focused(&results, cx);

    cx.simulate_keystrokes("enter");
    cx.simulate_input("ad");
    cx.simulate_keystrokes("enter");
    assert_eq!(value(&results, 1, 1, cx), text("Ada"));

    cx.simulate_keystrokes("enter ctrl-n ctrl-n ctrl-n enter");
    assert_eq!(value(&results, 1, 1, cx), Some(None));

    cx.simulate_keystrokes("enter escape");
    assert!(!is_editing(&results, cx));
    assert_eq!(value(&results, 1, 1, cx), Some(None));
    assert_table_focused(&results, cx);

    cx.simulate_keystrokes("enter");
    click("table-cell-0-0", cx);
    assert!(!is_editing(&results, cx));
    assert_eq!(value(&results, 1, 1, cx), Some(None));
}

#[gpui::test]
async fn test_toolbar_and_new_row_line(cx: &mut TestAppContext) {
    let (test, results) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;
    assert!(cx.debug_bounds("results-toolbar-save").is_none());

    click("results-toolbar-new-row", cx);
    assert_eq!(shown(&results, cx).len(), 3);
    assert_table_focused(&results, cx);
    click("results-new-row-line", cx);
    assert_eq!(shown(&results, cx).len(), 4);
    assert_table_focused(&results, cx);
    click("results-toolbar-delete-rows", cx);
    assert_eq!(shown(&results, cx).len(), 3);
    click("results-toolbar-undo", cx);
    assert_eq!(shown(&results, cx).len(), 4);
    click("results-toolbar-redo", cx);
    assert_eq!(shown(&results, cx).len(), 3);
    click("results-toolbar-undo", cx);
    click("results-toolbar-discard", cx);
    cx.simulate_prompt_answer("Discard");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);
    assert_table_focused(&results, cx);

    click("table-cell-0-0", cx);
    click("results-toolbar-duplicate-row", cx);
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx).len(), 3);
    assert_table_focused(&results, cx);

    // A button stages what is being typed before it acts.
    cx.simulate_keystrokes("g g 0 l enter");
    cx.simulate_input("Eve");
    click("results-toolbar-save", cx);
    let statements = wait_for_review(&workspace, cx);
    assert_eq!(statements.len(), 2, "{statements:?}");
}

#[gpui::test]
async fn test_cell_and_header_menus(cx: &mut TestAppContext) {
    let (test, results) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        cx,
        directory: _directory,
        ..
    } = test;

    right_click("table-cell-1-1", cx);
    assert_eq!(focused_cell(&results, cx), Some((1, 1)));
    click("MENU_ITEM-Set to NULL", cx);
    assert_eq!(value(&results, 1, 1, cx), Some(None));
    assert_table_focused(&results, cx);

    right_click("table-cell-0-1", cx);
    click("MENU_ITEM-Copy", cx);
    assert_eq!(copied(cx), "Ada");

    right_click("table-cell-0-1", cx);
    click("MENU_ITEM-Edit", cx);
    assert!(is_editing(&results, cx));
    cx.simulate_keystrokes("enter");

    right_click("table-cell-0-1", cx);
    click("MENU_ITEM-Filter by This Value", cx);
    assert_eq!(shown(&results, cx), ["0\tAda"]);
    right_click("table-cell-0-1", cx);
    click("MENU_ITEM-Clear Column Filter", cx);
    assert_eq!(shown(&results, cx).len(), 2);

    // A right-click inside a selection keeps it.
    cx.simulate_keystrokes("g g 0 v j");
    right_click("table-cell-0-0", cx);
    assert_eq!(selection_size(&results, cx), Some((2, 1)));
    click("MENU_ITEM-Delete Rows", cx);
    results.read_with(cx, |results, _| {
        assert_eq!(results.staged.deleted_rows().collect::<Vec<_>>(), [0, 1]);
    });
    cx.simulate_keystrokes("u u");

    right_click("table-header-0", cx);
    click("MENU_ITEM-Sort Descending", cx);
    assert_eq!(shown(&results, cx), ["1\tBob", "0\tAda"]);
    right_click("table-header-0", cx);
    click("MENU_ITEM-Clear Sort", cx);
    assert_eq!(shown(&results, cx), ["0\tAda", "1\tBob"]);
    right_click("table-header-1", cx);
    click("MENU_ITEM-Copy Column Name", cx);
    assert_eq!(copied(cx), "name");
    assert_table_focused(&results, cx);
}

#[gpui::test]
async fn test_selects_rows_by_their_numbers(cx: &mut TestAppContext) {
    let (test, results) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        cx,
        directory: _directory,
        ..
    } = test;

    click("table-row-number-1", cx);
    assert_eq!(selection_size(&results, cx), Some((1, 2)));
    assert_table_focused(&results, cx);

    click("table-row-number-0", cx);
    let second = bounds("table-row-number-1", cx).center();
    cx.simulate_click(second, Modifiers::shift());
    assert_eq!(selection_size(&results, cx), Some((2, 2)));

    click("table-row-number-1", cx);
    let from = bounds("table-row-number-1", cx).center();
    let to = bounds("table-row-number-0", cx).center();
    drag(from, to, cx);
    assert_eq!(selection_size(&results, cx), Some((2, 2)));
    results.read_with(cx, |results, _| assert_eq!(results.mode, Mode::Normal));

    cx.simulate_keystrokes("delete");
    assert_eq!(change_count(&results, cx), 2);
}

#[gpui::test]
async fn test_refreshes_results(cx: &mut TestAppContext) {
    let (test, results) = setup_users(SELECT_USERS, cx).await;
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = test;
    run(&view, "INSERT INTO users VALUES (2, 'Cy')", cx).await;
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&results, true, true, window, cx);
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("j l f5");
    wait_for_task(&results, cx);
    assert_eq!(shown(&results, cx).len(), 3);
    assert_eq!(focused_cell(&results, cx), Some((1, 1)));

    cx.simulate_keystrokes("d d shift-r");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 1);
    cx.simulate_keystrokes("ctrl-shift-r");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Refresh");
    wait_for_task(&results, cx);
    assert_eq!(change_count(&results, cx), 0);
    assert_eq!(shown(&results, cx).len(), 3);

    let results = open_results(&view, &workspace, "SELECT 1; SELECT 2", cx).await;
    cx.simulate_keystrokes("shift-r");
    assert!(
        status(&results, cx).contains("can be run again"),
        "{}",
        status(&results, cx)
    );
}

#[gpui::test]
async fn test_opens_results_where_the_settings_say(cx: &mut TestAppContext) {
    init_vim(cx);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory: _directory,
        ..
    } = setup_query_view("", cx).await;
    create_users(&view, cx).await;
    let query_pane = pane_of(&workspace, &view, cx);

    run(&view, SELECT_USERS, cx).await;
    let first = results_views(&workspace, cx).remove(0);
    assert_eq!(pane_of(&workspace, &first, cx), query_pane);
    assert_eq!(active_item(&query_pane, cx), first.entity_id());
    assert_table_focused(&first, cx);
    assert_eq!(focused_cell(&first, cx), Some((0, 0)));

    cx.simulate_keystrokes("g q");
    cx.run_until_parked();
    assert_eq!(active_item(&query_pane, cx), view.entity_id());
    assert_editor_focused(&view, cx);

    run(&view, SELECT_USERS, cx).await;
    let titles = |cx: &mut VisualTestContext| {
        query_pane.read_with(cx, |pane, cx| {
            pane.items()
                .map(|item| item.tab_content_text(0, cx).to_string())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(titles(cx), ["local", "local results 1", "local results 2"]);

    // The user looks at earlier results while the statement runs.
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&view, true, true, window, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        view.run(SELECT_USERS.to_string(), window, cx);
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&first, true, true, window, cx);
    });
    wait_for_query(&view, cx).await;
    assert_eq!(results_views(&workspace, cx).len(), 3);
    assert_eq!(active_item(&query_pane, cx), first.entity_id());
    assert_table_focused(&first, cx);

    // And in another pane.
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.activate_item(&view, true, true, window, cx);
    });
    cx.run_until_parked();
    view.update_in(cx, |view, window, cx| {
        view.run(SELECT_USERS.to_string(), window, cx);
    });
    let other = workspace.update_in(cx, |workspace, window, cx| {
        let other = workspace.split_pane(query_pane.clone(), SplitDirection::Right, window, cx);
        let item = cx.new(workspace::item::test::TestItem::new);
        workspace.add_item(other.clone(), Box::new(item), None, true, true, window, cx);
        other
    });
    wait_for_query(&view, cx).await;
    assert_eq!(active_item(&query_pane, cx), view.entity_id());
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.active_pane(), &other);
    });

    for (location, is_below) in [
        (ResultsLocation::SplitDown, true),
        (ResultsLocation::SplitRight, false),
    ] {
        set_results_location(location, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&view, true, true, window, cx);
        });
        cx.run_until_parked();
        run(&view, SELECT_USERS, cx).await;
        let latest = results_views(&workspace, cx)
            .into_iter()
            .max_by_key(|results| results.entity_id())
            .unwrap();
        let results_pane = pane_of(&workspace, &latest, cx);
        assert_ne!(results_pane, query_pane);
        assert_editor_focused(&view, cx);
        let direction = if is_below {
            SplitDirection::Down
        } else {
            SplitDirection::Right
        };
        workspace.update(cx, |workspace, cx| {
            assert_eq!(
                workspace.find_pane_in_direction(direction, cx),
                Some(results_pane.clone())
            );
        });
        assert_eq!(active_item(&results_pane, cx), latest.entity_id());
    }

    set_results_location(ResultsLocation::NewTab, cx);
    let count = query_pane.read_with(cx, |pane, _| pane.items_len());
    run(&view, SELECT_USERS, cx).await;
    query_pane.read_with(cx, |pane, _| assert_eq!(pane.items_len(), count + 1));

    let latest = results_views(&workspace, cx)
        .into_iter()
        .max_by_key(|results| results.entity_id())
        .unwrap();
    query_pane.update_in(cx, |pane, window, cx| {
        pane.remove_item(view.entity_id(), false, false, window, cx);
    });
    cx.run_until_parked();
    assert_table_focused(&latest, cx);
    cx.simulate_keystrokes("g q");
    assert!(
        status(&latest, cx).contains("was closed"),
        "{}",
        status(&latest, cx)
    );
}
