//! The vim keys of the results table, yanking, pasting and searching.

use gpui::ClipboardItem;
use search::BufferSearchBar;

use super::*;
use crate::clipboard_text::{ClippedShape, Clipping};

const SELECT_ITEMS: &str = "SELECT * FROM items ORDER BY id";

struct Items<'a> {
    view: Entity<QueryView>,
    workspace: Entity<Workspace>,
    results: Entity<ResultsView>,
    search_bar: Entity<BufferSearchBar>,
    cx: &'a mut VisualTestContext,
    _directory: TempDir,
}

/// Opens the results of `statement` on a table of three items, in a pane with a search bar.
async fn setup_items<'a>(statement: &str, cx: &'a mut TestAppContext) -> Items<'a> {
    init_vim(cx);
    cx.update(search::init);
    let QueryViewTest {
        view,
        workspace,
        cx,
        directory,
        ..
    } = setup_query_view("", cx).await;
    workspace.update(cx, |workspace, _| {
        workspace.register_action(crate::results_view::submit_search);
    });
    let pane = pane_of(&workspace, &view, cx);
    let search_bar = pane.update_in(cx, |pane, window, cx| {
        let search_bar = cx.new(|cx| BufferSearchBar::new(None, window, cx));
        pane.toolbar().update(cx, |toolbar, cx| {
            toolbar.add_item(search_bar.clone(), window, cx)
        });
        search_bar
    });
    run(
        &view,
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT, price TEXT)",
        cx,
    )
    .await;
    run(
        &view,
        "INSERT INTO items VALUES (1, 'apple', 'red', '1.50'), (2, 'banana', NULL, '2'), \
         (3, 'cherry', '', 'abc')",
        cx,
    )
    .await;
    let results = open_results(&view, &workspace, statement, cx).await;
    wait_for_columns(&results, cx);
    Items {
        view,
        workspace,
        results,
        search_bar,
        cx,
        _directory: directory,
    }
}

fn wait_for_columns(results: &Entity<ResultsView>, cx: &mut VisualTestContext) {
    wait_until(cx, "the column details", |cx| {
        results.read_with(cx, |results, _| {
            !results.has_editable_rows || !results.column_details.is_empty()
        })
    });
}

const ROWS: [&str; 3] = [
    "1\tapple\tred\t1.50",
    "2\tbanana\tNULL\t2",
    "3\tcherry\t\tabc",
];

fn keys(keystrokes: &str, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

/// Types into the open input and confirms it.
fn type_value(text: &str, cx: &mut VisualTestContext) {
    assert!(cx.debug_bounds("table-embedded-cell").is_some());
    cx.simulate_input(text);
    keys("enter", cx);
}

fn cursor(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> (usize, usize) {
    results.read_with(cx, |results, cx| {
        results.table.read(cx).focused_cell().unwrap()
    })
}

fn selected(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> (usize, usize) {
    results.read_with(cx, |results, cx| {
        results.table.read(cx).selection_size().unwrap()
    })
}

fn mode(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Mode {
    results.read_with(cx, |results, _| results.mode)
}

fn grid(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Vec<String> {
    shown(results, cx)
}

/// Every command is one step, so one undo brings back the rows as they were.
fn undo_all_of_one_command(results: &Entity<ResultsView>, cx: &mut VisualTestContext) {
    keys("u", cx);
    assert_eq!(grid(results, cx), ROWS);
    assert_eq!(change_count(results, cx), 0);
}

#[gpui::test]
async fn test_motions_and_counts(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    for (keystrokes, expected) in [
        ("2 l", (0, 2)),
        ("9 l", (0, 3)),
        ("w", (1, 0)),
        ("b", (0, 3)),
        ("e", (1, 0)),
        ("3 w", (1, 3)),
        ("^", (1, 0)),
        ("$", (1, 3)),
        ("0", (1, 0)),
        ("j", (2, 0)),
        ("g g", (0, 0)),
        ("shift-g", (2, 0)),
        ("2 shift-g", (1, 0)),
        ("1 0 shift-g", (2, 0)),
        ("3 g g", (2, 0)),
        ("{", (0, 0)),
        ("}", (2, 0)),
        ("2 k", (0, 0)),
        ("ctrl-d", (2, 0)),
        ("ctrl-u", (0, 0)),
        // A command that takes no count drops it.
        ("2 v escape j", (1, 0)),
        ("2 escape j", (2, 0)),
    ] {
        keys(keystrokes, cx);
        assert_eq!(cursor(&results, cx), expected, "{keystrokes}");
    }

    keys("1 2", cx);
    results.read_with(cx, |results, _| assert_eq!(results.pending_count, Some(12)));
    keys("escape", cx);
    results.read_with(cx, |results, _| assert_eq!(results.pending_count, None));
}

#[gpui::test]
async fn test_visual_modes(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    keys("l v j l", cx);
    assert_eq!(mode(&results, cx), Mode::Visual);
    assert_eq!(selected(&results, cx), (2, 2));
    keys("o", cx);
    assert_eq!(cursor(&results, cx), (0, 1));
    assert_eq!(selected(&results, cx), (2, 2));
    keys("shift-v", cx);
    assert_eq!(mode(&results, cx), Mode::VisualLine);
    assert_eq!(selected(&results, cx), (2, 4));
    keys("ctrl-v", cx);
    assert_eq!(mode(&results, cx), Mode::Visual);
    assert_eq!(selected(&results, cx), (2, 2));
    keys("v", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    assert_eq!(selected(&results, cx), (1, 1));

    keys("g g 0 shift-v 2 j", cx);
    assert_eq!(selected(&results, cx), (3, 4));
    keys("shift-v", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    keys("shift-v escape", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    keys("v w", cx);
    assert_eq!(selected(&results, cx), (1, 2));
    keys("$ escape", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    assert_eq!(change_count(&results, cx), 0);
}

#[gpui::test]
async fn test_replacing_values(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    for keystrokes in ["r", "s", "c w", "c i w", "c l", "shift-c"] {
        keys("g g 0 l", cx);
        keys(keystrokes, cx);
        type_value("kiwi", cx);
        assert_eq!(grid(&results, cx)[0], "1\tkiwi\tred\t1.50", "{keystrokes}");
        undo_all_of_one_command(&results, cx);
    }
    // The first editable cell of the row, whatever the cursor is on.
    for keystrokes in ["c c", "shift-s"] {
        keys("g g 0 l l", cx);
        keys(keystrokes, cx);
        type_value("7", cx);
        assert_eq!(grid(&results, cx)[0], "7\tapple\tred\t1.50", "{keystrokes}");
        undo_all_of_one_command(&results, cx);
    }
    keys("g g 0 l shift-i", cx);
    cx.simulate_input("1");
    keys("enter", cx);
    assert_eq!(grid(&results, cx)[0], "11\tapple\tred\t1.50");
    undo_all_of_one_command(&results, cx);
    keys("g g 0 shift-a", cx);
    cx.simulate_input("1");
    keys("enter", cx);
    assert_eq!(grid(&results, cx)[0], "1\tapple\tred\t1.501");
    undo_all_of_one_command(&results, cx);

    // One value for a block, and "." at another place with the same extent.
    keys("g g 0 l v j l r", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    type_value("x", cx);
    assert_eq!(grid(&results, cx)[..2], ["1\tx\tx\t1.50", "2\tx\tx\t2"]);
    undo_all_of_one_command(&results, cx);
    keys("g g 0 l shift-v c", cx);
    type_value("5", cx);
    assert_eq!(grid(&results, cx)[0], "5\t5\t5\t5");
    keys("j .", cx);
    assert_eq!(grid(&results, cx)[1], "2\t5\t5\t5");
    keys("u u", cx);
    assert_eq!(grid(&results, cx), ROWS);

    keys("g g 0 l r", cx);
    type_value("fig", cx);
    keys("j .", cx);
    assert_eq!(grid(&results, cx)[1], "2\tfig\tNULL\t2");
}

#[gpui::test]
async fn test_uneditable_cells_are_skipped_and_counted(cx: &mut TestAppContext) {
    let statement = "SELECT id, upper(name) AS shout, name FROM items ORDER BY id";
    let Items { results, cx, .. } = setup_items(statement, cx).await;

    keys("l v l r", cx);
    type_value("x", cx);
    assert_eq!(grid(&results, cx)[0], "1\tAPPLE\tx");
    assert_eq!(status(&results, cx), "Set 1 cell; 1 can't be edited");

    keys("g g 0 l v j l x", cx);
    assert!(
        status(&results, cx).contains("name can't be NULL"),
        "{}",
        status(&results, cx)
    );

    keys("g g 0 l r", cx);
    assert!(cx.debug_bounds("table-embedded-cell").is_none());
    assert!(
        status(&results, cx).contains("can't edit this cell"),
        "{}",
        status(&results, cx)
    );
}

#[gpui::test]
async fn test_clearing_cells(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    for keystrokes in ["x", "d w", "d l", "d i w", "shift-d"] {
        keys("g g 0 l l", cx);
        keys(keystrokes, cx);
        assert_eq!(
            grid(&results, cx)[0],
            "1\tapple\tNULL\t1.50",
            "{keystrokes}"
        );
        undo_all_of_one_command(&results, cx);
    }
    keys("g g 0 l l 5 x", cx);
    assert_eq!(grid(&results, cx)[0], "1\tapple\tNULL\tNULL");
    keys("j .", cx);
    assert_eq!(grid(&results, cx)[1], "2\tbanana\tNULL\tNULL");
    keys("2 u", cx);
    assert_eq!(grid(&results, cx), ROWS);

    keys("g g 0 l x", cx);
    assert!(status(&results, cx).contains("name can't be NULL"));
    assert_eq!(change_count(&results, cx), 0);

    keys("g g 0 l l v j l d", cx);
    assert_eq!(mode(&results, cx), Mode::Normal);
    assert_eq!(
        grid(&results, cx)[..2],
        ["1\tapple\tNULL\tNULL", "2\tbanana\tNULL\tNULL"]
    );
    undo_all_of_one_command(&results, cx);

    // In a new row, cleared cells go back to the default.
    keys("o", cx);
    type_value("9", cx);
    keys("x", cx);
    assert_eq!(grid(&results, cx)[3], "DEFAULT\tDEFAULT\tDEFAULT\tDEFAULT");
}

#[gpui::test]
async fn test_deleting_rows(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;
    let deleted = |results: &Entity<ResultsView>, cx: &mut VisualTestContext| {
        results.read_with(cx, |results, _| {
            results.staged.deleted_rows().collect::<Vec<_>>()
        })
    };

    for (keystrokes, expected) in [
        ("g g d d", vec![0]),
        ("g g 2 d d", vec![0, 1]),
        ("g g j d j", vec![1, 2]),
        ("g g j d k", vec![0, 1]),
        ("g g j d shift-g", vec![1, 2]),
        ("g g j d g g", vec![0, 1]),
        ("g g shift-v j d", vec![0, 1]),
        ("g g j shift-v j x", vec![1, 2]),
    ] {
        keys(keystrokes, cx);
        assert_eq!(deleted(&results, cx), expected, "{keystrokes}");
        assert_eq!(mode(&results, cx), Mode::Normal);
        keys("u", cx);
        assert_eq!(deleted(&results, cx), Vec::<usize>::new(), "{keystrokes}");
    }

    keys("g g d d d d", cx);
    assert_eq!(deleted(&results, cx), Vec::<usize>::new());
    keys("g g d d j .", cx);
    assert_eq!(deleted(&results, cx), [0, 1]);
    keys("2 u ctrl-r", cx);
    assert_eq!(deleted(&results, cx), [0]);
    keys("2 ctrl-r", cx);
    assert_eq!(deleted(&results, cx), [0, 1]);
}

#[gpui::test]
async fn test_opening_rows(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    for keystrokes in ["o", "shift-o"] {
        keys(keystrokes, cx);
        type_value("4", cx);
        assert_eq!(grid(&results, cx)[3], "4\tDEFAULT\tDEFAULT\tDEFAULT");
        undo_all_of_one_command(&results, cx);
    }
    // Filling in the row with tab is part of adding it.
    keys("o", cx);
    cx.simulate_input("4");
    keys("tab", cx);
    cx.simulate_input("date");
    keys("enter", cx);
    assert_eq!(grid(&results, cx)[3], "4\tdate\tDEFAULT\tDEFAULT");
    undo_all_of_one_command(&results, cx);

    keys("o enter", cx);
    assert_eq!(grid(&results, cx).len(), 4);
    undo_all_of_one_command(&results, cx);
}

#[gpui::test]
async fn test_incrementing_numbers(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    keys("$ ctrl-a", cx);
    assert_eq!(grid(&results, cx)[0], "1\tapple\tred\t2.50");
    undo_all_of_one_command(&results, cx);
    keys("5 ctrl-x", cx);
    assert_eq!(grid(&results, cx)[0], "1\tapple\tred\t-3.50");
    keys("j .", cx);
    assert_eq!(grid(&results, cx)[1], "2\tbanana\tNULL\t-3");
    keys("j ctrl-a", cx);
    assert!(status(&results, cx).contains("Only whole and decimal numbers"));
    assert_eq!(change_count(&results, cx), 2);
}

#[gpui::test]
async fn test_yanking_as_csv(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;
    let all = "1,apple,red,1.50\n2,banana,,2\n3,cherry,\"\",abc\n";
    let rows = |from: usize, to: usize| {
        all.lines()
            .skip(from)
            .take(to - from + 1)
            .map(|line| format!("{line}\n"))
            .collect::<String>()
    };

    for (keystrokes, expected) in [
        ("g g 0 y y", rows(0, 0)),
        ("g g 0 2 y y", rows(0, 1)),
        ("g g 0 j y j", rows(1, 2)),
        ("g g 0 j y k", rows(0, 1)),
        ("g g 0 j y shift-g", rows(1, 2)),
        ("g g 0 j y g g", rows(0, 1)),
        ("g g 0 shift-y", rows(0, 0)),
        ("g g 0 shift-v j y", rows(0, 1)),
        ("g g 0 v j shift-y", rows(0, 1)),
        ("g g 0 l y w", "apple".to_string()),
        ("g g 0 l y l", "apple".to_string()),
        ("g g 0 l y i w", "apple".to_string()),
        ("g g 0 l 2 y l", "apple,red\n".to_string()),
        ("g g 0 l v j l y", "apple,red\nbanana,\n".to_string()),
    ] {
        keys(keystrokes, cx);
        assert_eq!(copied(cx), expected, "{keystrokes}");
        assert_eq!(mode(&results, cx), Mode::Normal);
    }

    // A single cell is plain text, and staged values are copied.
    keys("g g 0 l r", cx);
    type_value("a \"b\", c", cx);
    keys("y l", cx);
    assert_eq!(copied(cx), "a \"b\", c");
    keys("y y", cx);
    assert_eq!(copied(cx), "1,\"a \"\"b\"\", c\",red,1.50\n");
    let metadata = cx.read_from_clipboard().and_then(|item| {
        item.entries().iter().find_map(|entry| match entry {
            gpui::ClipboardEntry::String(string) => string.metadata_json::<Clipping>(),
            _ => None,
        })
    });
    let metadata = metadata.unwrap();
    assert_eq!(metadata.shape, ClippedShape::Rows);
    assert_eq!(metadata.columns, ["id", "name", "note", "price"]);

    // A line break is quoted in a row and left as it is in a single cell.
    cx.write_to_clipboard(ClipboardItem::new_string("\"two\nlines\",x".to_string()));
    keys("g g 0 j l p", cx);
    keys("y l", cx);
    assert_eq!(copied(cx), "two\nlines");
    keys("y y", cx);
    assert_eq!(copied(cx), "2,\"two\nlines\",x,2\n");
}

#[gpui::test]
async fn test_pasting(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    // Rows become new rows without the primary key.
    keys("g g y y p", cx);
    assert_eq!(grid(&results, cx)[3], "DEFAULT\tapple\tred\t1.50");
    undo_all_of_one_command(&results, cx);
    keys("g g j y j 2 shift-p", cx);
    assert_eq!(
        grid(&results, cx)[3..],
        [
            "DEFAULT\tbanana\tNULL\t2",
            "DEFAULT\tcherry\t\tabc",
            "DEFAULT\tbanana\tNULL\t2",
            "DEFAULT\tcherry\t\tabc"
        ]
    );
    undo_all_of_one_command(&results, cx);
    keys("g g y y p .", cx);
    assert_eq!(grid(&results, cx).len(), 5);
    keys("2 u", cx);

    // Cells are written from the cursor, NULL and empty text as they are.
    keys("g g 0 l l v j l y g g 0 j j l l p", cx);
    assert_eq!(grid(&results, cx)[2], "3\tcherry\tred\t1.50");
    assert_eq!(
        status(&results, cx),
        "Pasted 2 cells; 2 didn't fit in the table"
    );
    undo_all_of_one_command(&results, cx);

    // One value fills the selection.
    keys("g g 0 l y l l v j p", cx);
    assert_eq!(
        grid(&results, cx)[..2],
        ["1\tapple\tapple\t1.50", "2\tbanana\tapple\t2"]
    );
    undo_all_of_one_command(&results, cx);

    let from_elsewhere = |text: &str, cx: &mut VisualTestContext| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    };
    from_elsewhere("plum\t\t\"a,b\"\npear\tx\n", cx);
    keys("g g 0 l p", cx);
    assert_eq!(
        grid(&results, cx)[..2],
        ["1\tplum\tNULL\ta,b", "2\tpear\tx\t2"]
    );
    undo_all_of_one_command(&results, cx);
    from_elsewhere("plum,\"\"\n", cx);
    keys("g g 0 l ctrl-v escape p", cx);
    assert_eq!(grid(&results, cx)[0], "1\tplum\t\t1.50");
    undo_all_of_one_command(&results, cx);
}

#[gpui::test]
async fn test_pasting_too_many_rows(cx: &mut TestAppContext) {
    let Items { results, cx, .. } = setup_items(SELECT_ITEMS, cx).await;

    keys("g g 0 y j 2 p", cx);
    assert_eq!(grid(&results, cx).len(), 7);
    let changes = change_count(&results, cx);

    for (keystrokes, new_rows) in [("g g 5 0 0 1 p", 10_002), ("9 9 9 9 9 9 .", 1_999_998)] {
        keys(keystrokes, cx);
        assert_eq!(
            status(&results, cx),
            format!("Pasting {new_rows} rows at once is too many; the limit is 10000")
        );
        assert_eq!(grid(&results, cx).len(), 7, "{keystrokes}");
        assert_eq!(change_count(&results, cx), changes, "{keystrokes}");
    }

    keys(".", cx);
    assert_eq!(grid(&results, cx).len(), 11);
}

#[gpui::test]
async fn test_pasting_into_read_only_results(cx: &mut TestAppContext) {
    let statement = "SELECT DISTINCT name FROM items";
    let Items { results, cx, .. } = setup_items(statement, cx).await;

    cx.write_to_clipboard(ClipboardItem::new_string("plum".to_string()));
    keys("p", cx);
    assert!(
        status(&results, cx).contains("can't paste here"),
        "{}",
        status(&results, cx)
    );
    keys("y y p", cx);
    assert!(status(&results, cx).contains("can't change the rows"));
    assert_eq!(change_count(&results, cx), 0);
}

#[gpui::test]
async fn test_searching(cx: &mut TestAppContext) {
    let Items {
        view,
        workspace,
        results,
        search_bar,
        cx,
        ..
    } = setup_items(SELECT_ITEMS, cx).await;
    let assert_table_focused = |results: &Entity<ResultsView>, cx: &mut VisualTestContext| {
        results.update_in(cx, |results, window, cx| {
            assert!(results.table.focus_handle(cx).is_focused(window));
        });
    };

    // "an" is in "banana" only, "a" in three cells besides.
    keys("/ a enter", cx);
    assert_eq!(cursor(&results, cx), (0, 1));
    assert_table_focused(&results, cx);
    for expected in [(1, 1), (2, 3), (0, 1)] {
        keys("n", cx);
        assert_eq!(cursor(&results, cx), expected);
    }
    keys("shift-n", cx);
    assert_eq!(cursor(&results, cx), (2, 3));
    // "n" starts from wherever the cursor is.
    keys("g g 0 n", cx);
    assert_eq!(cursor(&results, cx), (0, 1));
    assert_table_focused(&results, cx);

    keys("g g 0 / a n a enter", cx);
    assert_eq!(cursor(&results, cx), (1, 1));
    keys("/", cx);
    keys("escape", cx);
    search_bar.read_with(cx, |search_bar, _| assert!(search_bar.is_dismissed()));
    assert_table_focused(&results, cx);

    // Staged values are found, and a null only by the whole word.
    keys("g g 0 l r", cx);
    type_value("mango", cx);
    keys("g g 0 / m a n g o enter", cx);
    assert_eq!(cursor(&results, cx), (0, 1));
    keys("g g 0 / n u l l enter", cx);
    assert_eq!(cursor(&results, cx), (1, 2));
    keys("/ u l enter", cx);
    keys("g g 0 n", cx);
    assert_eq!(cursor(&results, cx), (0, 0));

    keys("escape", cx);
    keys("ctrl-f", cx);
    search_bar.read_with(cx, |search_bar, _| assert!(!search_bar.is_dismissed()));
    keys("escape", cx);
    assert_table_focused(&results, cx);

    keys("g g 0 j l *", cx);
    assert_eq!(cursor(&results, cx), (1, 1));
    keys("escape", cx);

    // Rows hidden by a filter are not searched.
    results.update(cx, |results, cx| {
        results
            .table
            .update(cx, |table, cx| table.filter_by_value(2, 1, cx));
    });
    cx.run_until_parked();
    keys("/ a enter", cx);
    assert_eq!(cursor(&results, cx), (2, 3));
    keys("n", cx);
    assert_eq!(cursor(&results, cx), (2, 3));

    let other = open_results(&view, &workspace, "SELECT name FROM items", cx).await;
    keys("*", cx);
    keys("n", cx);
    assert_eq!(cursor(&other, cx), (0, 0));
}
