use std::{path::Path, sync::Arc};

use editor::Editor;
use fs::Fs as _;
use gpui::{Entity, Focusable as _, TestAppContext, UpdateGlobal as _, VisualTestContext};
use language::Point;
use project::{FakeFs, Project};
use project_panel::ProjectPanel;
use serde_json::json;
use util::path;
use workspace::{
    AppState, Item as _, MultiWorkspace, SplitDirection, Workspace,
    item::{ItemHandle as _, SaveOptions},
};

use super::*;
use crate::{registry::parse_marker, review::FolderChangeReview};

struct FolderTest<'a> {
    fs: Arc<FakeFs>,
    workspace: Entity<Workspace>,
    cx: &'a mut VisualTestContext,
}

fn tree() -> serde_json::Value {
    json!({
        "sub": { "inner.rs": "inner" },
        "a.rs": "a",
        "b.rs": "b",
        "c.rs": "c",
    })
}

async fn setup(tree: serde_json::Value, cx: &mut TestAppContext) -> FolderTest<'_> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        project_panel::init(cx);
        init(cx);
        cx.set_global(db::AppDatabase::test_new());
    });
    // In one update with the settings changes above, vim would miss that it was enabled.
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
        command_palette::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), tree).await;
    let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    FolderTest { fs, workspace, cx }
}

/// The text without the hidden markers.
fn without_markers(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| match parse_marker(line) {
            Some((_, length)) => line[length..].to_string(),
            None => line.to_string(),
        })
        .collect()
}

impl FolderTest<'_> {
    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.cx.run_until_parked();
    }

    async fn open_file(&mut self, path: &str) {
        self.workspace
            .update_in(self.cx, |workspace, window, cx| {
                let project_path = workspace
                    .project()
                    .read(cx)
                    .find_project_path(path, cx)
                    .unwrap();
                workspace.open_path(project_path, None, true, window, cx)
            })
            .await
            .unwrap();
        self.cx.run_until_parked();
    }

    /// Opens the folder of the project's root with `-` from one of its files.
    async fn open_root(&mut self) -> Entity<FolderEditor> {
        self.open_file(path!("/project/a.rs")).await;
        self.keys("-");
        self.folder_editor()
    }

    fn folder_editor(&mut self) -> Entity<FolderEditor> {
        self.workspace.read_with(self.cx, |workspace, cx| {
            workspace
                .active_item_as::<FolderEditor>(cx)
                .expect("a folder editor is active")
        })
    }

    fn editor(&mut self) -> Entity<Editor> {
        let view = self.folder_editor();
        view.read_with(self.cx, |view, _| view.editor().unwrap().clone())
    }

    fn lines(&mut self) -> Vec<String> {
        let editor = self.editor();
        editor.read_with(self.cx, |editor, cx| without_markers(&editor.text(cx)))
    }

    /// The name on the cursor's line, and the column in it.
    fn cursor(&mut self) -> (String, u32) {
        let editor = self.editor();
        editor.update(self.cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let cursor = editor.selections.newest::<Point>(&snapshot).head();
            let line = editor
                .text(cx)
                .split('\n')
                .nth(cursor.row as usize)
                .unwrap()
                .to_string();
            let marker = parse_marker(&line).map_or(0, |(_, length)| length);
            (line[marker..].to_string(), cursor.column - marker as u32)
        })
    }

    fn assert_markers_folded(&mut self) {
        let editor = self.editor();
        editor.update(self.cx, |editor, cx| {
            let displayed = editor.display_text(cx);
            assert!(!displayed.contains("/0"), "a marker shows in {displayed:?}");
        });
    }

    fn tab_title(&mut self) -> String {
        let view = self.folder_editor();
        view.read_with(self.cx, |view, cx| view.tab_content_text(0, cx).to_string())
    }

    fn is_dirty(&mut self) -> bool {
        let view = self.folder_editor();
        view.read_with(self.cx, |view, cx| view.is_dirty(cx))
    }

    fn save(&mut self) {
        self.keys("ctrl-s");
    }

    fn review(&mut self) -> Option<Entity<FolderChangeReview>> {
        self.workspace
            .read_with(self.cx, |workspace, cx| workspace.active_modal(cx))
    }

    fn reviewed(&mut self) -> Vec<String> {
        let review = self.review().expect("a review is open");
        review.read_with(self.cx, |review, _| {
            review
                .rows()
                .iter()
                .map(|row| row.text.to_string())
                .collect()
        })
    }

    fn confirm(&mut self) {
        self.keys("y");
    }

    fn save_and_confirm(&mut self) {
        self.save();
        assert!(self.review().is_some(), "no review opened");
        self.confirm();
        assert!(self.review().is_none());
        assert!(!self.cx.has_pending_prompt(), "saving failed");
        assert_eq!(self.toasts(), Vec::<String>::new(), "saving failed");
    }

    /// What went wrong was already shown by the review or a toast.
    fn assert_nothing_prompted(&mut self) {
        assert!(!self.cx.has_pending_prompt(), "a prompt opened");
    }

    fn toasts(&mut self) -> Vec<String> {
        self.workspace.read_with(self.cx, |workspace, _| {
            workspace
                .notification_ids()
                .iter()
                .map(|id| format!("{id:?}"))
                .collect()
        })
    }

    fn files(&self) -> Vec<String> {
        let root = Path::new(path!("/project"));
        let mut files = self
            .fs
            .files()
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    async fn content(&self, path: &str) -> String {
        self.fs
            .load(&Path::new(path!("/project")).join(path))
            .await
            .unwrap()
    }

    fn trashed(&self) -> Vec<String> {
        let root = Path::new(path!("/project"));
        self.fs
            .trashed_paths()
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect()
    }
}

const UNTOUCHED: [&str; 4] = ["a.rs", "b.rs", "c.rs", "sub/inner.rs"];

#[gpui::test]
async fn test_opening_and_navigating(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_file(path!("/project/b.rs")).await;
    test.keys("-");
    assert_eq!(test.tab_title(), "project/");
    assert_eq!(test.lines(), ["sub/", "a.rs", "b.rs", "c.rs"]);
    assert_eq!(test.cursor(), ("b.rs".into(), 0));
    test.assert_markers_folded();
    assert!(!test.is_dirty());
    let editor = test.editor();
    editor.update_in(test.cx, |editor, window, cx| {
        assert!(editor.focus_handle(cx).is_focused(window));
    });
    let view = test.folder_editor();
    test.cx.update(|_, cx| {
        assert_eq!(
            view.read(cx).tab_tooltip_text(cx).unwrap().as_ref(),
            path!("/project")
        );
        assert!(view.project_path(cx).is_none());
        assert!(view.project_entry_ids(cx).is_empty());
    });

    // There is nothing above the root.
    test.keys("-");
    assert_eq!(test.tab_title(), "project/");

    test.keys("g g enter");
    assert_eq!(test.tab_title(), "sub/");
    assert_eq!(test.lines(), ["inner.rs"]);
    assert_eq!(test.cursor(), ("inner.rs".into(), 0));
    test.assert_markers_folded();

    test.keys("-");
    assert_eq!(test.tab_title(), "project/");
    assert_eq!(test.cursor(), ("sub/".into(), 0));

    test.keys("j enter");
    test.workspace.read_with(test.cx, |workspace, cx| {
        let path = workspace.active_item(cx).unwrap().project_path(cx).unwrap();
        assert_eq!(path.path.as_unix_str(), "a.rs");
    });

    // The open folder editor is used again.
    test.open_file(path!("/project/sub/inner.rs")).await;
    test.keys("-");
    assert_eq!(test.tab_title(), "sub/");
    test.workspace.read_with(test.cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<FolderEditor>(cx).count(), 1);
    });
}

#[gpui::test]
async fn test_opening_without_vim_keys(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.cx.update(|_, cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| settings.vim_mode = Some(false));
        });
    });
    test.open_file(path!("/project/sub/inner.rs")).await;
    test.keys("alt-shift-n");
    assert_eq!(test.tab_title(), "sub/");
    assert_eq!(test.cursor(), ("inner.rs".into(), 0));

    test.keys("backspace");
    assert_eq!(test.lines(), ["inner.rs"]);
    test.keys("x backspace y");
    assert_eq!(test.lines(), ["yinner.rs"]);
    test.keys("home z");
    assert_eq!(test.lines(), ["zyinner.rs"]);

    test.keys("alt-up");
    assert_eq!(test.tab_title(), "project/");
    test.keys("ctrl-enter");
    assert_eq!(test.tab_title(), "sub/");
    assert_eq!(test.lines(), ["zyinner.rs"]);
}

#[gpui::test]
async fn test_opening_from_the_project_panel(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    let panel = test
        .workspace
        .update_in(test.cx, |workspace, window, cx| {
            let workspace = workspace.weak_handle();
            cx.spawn_in(window, async move |_, cx| {
                ProjectPanel::load(workspace, cx.clone()).await
            })
        })
        .await
        .unwrap();
    test.workspace.update_in(test.cx, |workspace, window, cx| {
        workspace.add_panel(panel, window, cx);
        workspace.focus_panel::<ProjectPanel>(window, cx);
    });
    test.cx.run_until_parked();
    // Selects the root, then `sub`.
    test.keys("j");
    test.keys("j");
    test.keys("alt-shift-n");
    assert_eq!(test.tab_title(), "sub/");

    // A selected file shows its folder.
    test.workspace.update_in(test.cx, |workspace, window, cx| {
        workspace.focus_panel::<ProjectPanel>(window, cx);
    });
    test.cx.run_until_parked();
    test.keys("j");
    test.keys("alt-shift-n");
    assert_eq!(test.tab_title(), "project/");
    assert_eq!(test.cursor(), ("a.rs".into(), 0));
}

#[gpui::test]
async fn test_shown_folder_that_is_renamed(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("g g c c");
    test.cx.simulate_input("lib");
    test.keys("escape enter");
    assert_eq!(test.tab_title(), "sub/");
    test.keys("c c");
    test.cx.simulate_input("renamed.rs");
    test.keys("escape");

    test.save();
    assert_eq!(
        test.reviewed(),
        ["Rename sub/inner.rs → sub/renamed.rs", "Rename sub/ → lib/"]
    );
    test.confirm();
    assert_eq!(test.files(), ["a.rs", "b.rs", "c.rs", "lib/renamed.rs"]);
    assert_eq!(test.tab_title(), "lib/");
    assert_eq!(test.lines(), ["renamed.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_names_with_line_breaks(cx: &mut TestAppContext) {
    let mut test = setup(json!({ "a.rs": "a", "two\nlines": "kept" }), cx).await;
    let view = test.open_root().await;
    assert_eq!(test.lines(), ["a.rs"]);
    view.read_with(test.cx, |view, _| {
        assert_eq!(view.folders[0].hidden_names, 1)
    });
    test.keys("d d");
    test.save();
    assert_eq!(test.reviewed(), ["Move to trash (1)", "Move to trash a.rs"]);
    test.confirm();
    assert_eq!(test.files(), ["two\nlines"]);
}

#[gpui::test]
async fn test_opening_without_a_folder(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    let project = test
        .workspace
        .read_with(test.cx, |workspace, _| workspace.project().clone());
    project.update(test.cx, |project, cx| {
        let worktree = project.worktrees(cx).next().unwrap().read(cx).id();
        project.remove_worktree(worktree, cx);
    });
    test.cx.run_until_parked();
    test.cx.dispatch_action(OpenFolder);
    test.cx.run_until_parked();
    assert_eq!(test.toasts().len(), 1);
    test.workspace.read_with(test.cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<FolderEditor>(cx).count(), 0);
    });
}

#[gpui::test]
async fn test_counts_and_operators_keep_the_vim_motion(cx: &mut TestAppContext) {
    let mut test = setup(json!({ "lines.txt": "one\ntwo\nthree\nfour\nfive" }), cx).await;
    test.open_file(path!("/project/lines.txt")).await;
    let editor = test.workspace.read_with(test.cx, |workspace, cx| {
        workspace.active_item_as::<Editor>(cx).unwrap()
    });
    let row = |test: &mut FolderTest| {
        editor.update(test.cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor.selections.newest::<Point>(&snapshot).head().row
        })
    };
    test.keys("shift-g");
    test.keys("3 -");
    assert_eq!(row(&mut test), 1);
    test.keys("shift-g v -");
    assert_eq!(row(&mut test), 3);
    test.keys("escape shift-g d -");
    editor.read_with(test.cx, |editor, cx| {
        assert_eq!(editor.text(cx), "one\ntwo\nthree");
    });
    test.workspace.read_with(test.cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<FolderEditor>(cx).count(), 0);
    });
    test.keys("-");
    assert_eq!(test.tab_title(), "project/");
}

#[gpui::test]
async fn test_cursor_stays_behind_the_marker(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("0");
    assert_eq!(test.cursor(), ("a.rs".into(), 0));
    test.keys("h h");
    assert_eq!(test.cursor(), ("a.rs".into(), 0));
    test.keys("l l j");
    assert_eq!(test.cursor(), ("b.rs".into(), 2));
    test.keys("k k");
    assert_eq!(test.cursor(), ("sub/".into(), 2));
    test.keys("g g 0");
    assert_eq!(test.cursor(), ("sub/".into(), 0));
    test.keys("j");
    assert_eq!(test.cursor(), ("a.rs".into(), 0));

    test.keys("i backspace backspace");
    assert_eq!(test.lines(), ["sub/", "a.rs", "b.rs", "c.rs"]);
    test.keys("x y backspace escape");
    assert_eq!(test.lines(), ["sub/", "xa.rs", "b.rs", "c.rs"]);
    test.assert_markers_folded();

    test.keys("z shift-r");
    test.assert_markers_folded();
}

#[gpui::test]
async fn test_renaming(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;

    test.keys("c w");
    test.cx.simulate_input("x");
    test.keys("escape j c c");
    test.cx.simulate_input("y.rs");
    test.keys("escape j shift-a");
    test.cx.simulate_input(".bak");
    test.keys("escape g g shift-s");
    test.cx.simulate_input("lib/");
    test.keys("escape");
    assert_eq!(test.lines(), ["lib/", "x.rs", "y.rs", "c.rs.bak"]);
    test.assert_markers_folded();
    assert!(test.is_dirty());

    test.save();
    assert_eq!(
        test.reviewed(),
        [
            "Rename sub/ → lib/",
            "Rename a.rs → x.rs",
            "Rename b.rs → y.rs",
            "Rename c.rs → c.rs.bak",
        ]
    );
    let review = test.review().unwrap();
    review.read_with(test.cx, |review, _| {
        assert_eq!(review.headline(), "Apply 4 changes?");
    });
    test.keys("j j k");
    review.read_with(test.cx, |review, _| assert_eq!(review.selected(), 1));
    assert_eq!(test.files(), UNTOUCHED);
    test.confirm();
    assert_eq!(test.files(), ["c.rs.bak", "lib/inner.rs", "x.rs", "y.rs"]);
    assert_eq!(test.content("x.rs").await, "a");
    assert_eq!(test.content("y.rs").await, "b");
    assert!(!test.is_dirty());
    assert_eq!(test.lines(), ["lib/", "c.rs.bak", "x.rs", "y.rs"]);
    assert_eq!(test.cursor().0, "lib/");
    test.assert_markers_folded();
}

#[gpui::test]
async fn test_one_undo_reverts_changing_a_name(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("c c");
    test.cx.simulate_input("z.rs");
    test.keys("escape");
    assert_eq!(test.lines(), ["sub/", "z.rs", "b.rs", "c.rs"]);
    test.keys("u");
    assert_eq!(test.lines(), ["sub/", "a.rs", "b.rs", "c.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_review_can_be_cancelled(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d");
    for dismiss in ["n", "q", "escape"] {
        test.save();
        assert_eq!(test.reviewed(), ["Move to trash (1)", "Move to trash a.rs"]);
        test.keys(dismiss);
        assert!(test.review().is_none());
        test.assert_nothing_prompted();
        assert_eq!(test.files(), UNTOUCHED);
        assert_eq!(test.lines(), ["sub/", "b.rs", "c.rs"]);
        assert!(test.is_dirty());
    }

    test.save_and_confirm();
    assert_eq!(test.files(), ["b.rs", "c.rs", "sub/inner.rs"]);
    assert_eq!(test.trashed(), ["a.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_undo_restores_the_marker(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d u");
    assert_eq!(test.lines(), ["sub/", "a.rs", "b.rs", "c.rs"]);
    test.assert_markers_folded();
    assert!(!test.is_dirty());
}

const LISTED: [&str; 4] = ["sub/", "a.rs", "b.rs", "c.rs"];

#[gpui::test]
async fn test_insert_deletions_stop_at_the_marker(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    for deletion in [
        "ctrl-u",
        "ctrl-w ctrl-w ctrl-w",
        "ctrl-backspace ctrl-backspace ctrl-backspace",
        "ctrl-alt-backspace ctrl-alt-backspace ctrl-alt-backspace",
    ] {
        test.keys("shift-a");
        test.keys(deletion);
        assert_eq!(test.lines(), ["sub/", "", "b.rs", "c.rs"], "{deletion}");
        assert_eq!(test.cursor(), (String::new(), 0), "{deletion}");
        test.assert_markers_folded();

        // Directly after the marker there is nothing left to take.
        test.keys("ctrl-u ctrl-w ctrl-backspace ctrl-alt-backspace backspace shift-backspace");
        assert_eq!(test.lines(), ["sub/", "", "b.rs", "c.rs"], "{deletion}");

        test.cx.simulate_input("z.rs");
        test.keys("escape");
        assert_eq!(test.lines(), ["sub/", "z.rs", "b.rs", "c.rs"], "{deletion}");
        test.save();
        assert_eq!(test.reviewed(), ["Rename a.rs → z.rs"], "{deletion}");
        test.keys("n");
        test.keys("u");
        assert_eq!(test.lines(), LISTED, "one undo after {deletion}");
        test.assert_markers_folded();
        assert!(!test.is_dirty());
    }
}

#[gpui::test]
async fn test_deletions_on_new_lines_are_unchanged(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("o");
    test.cx.simulate_input("new.rs");
    test.keys("ctrl-u");
    assert_eq!(test.lines(), ["sub/", "a.rs", "", "b.rs", "c.rs"]);
    test.keys("escape");
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_normal_deletions_keep_the_marker(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    for (keys, expected) in [
        ("shift-x", "a.rs"),
        ("d b", "a.rs"),
        ("c b escape", "a.rs"),
        ("$ d 0", "s"),
        ("$ d ^", "s"),
        ("$ c 0 x escape", "xs"),
        ("$ c ^ x escape", "xs"),
        ("$ d b", "a.s"),
        ("l d b", ".rs"),
        ("v $ h d", ""),
    ] {
        test.keys(keys);
        let lines = test.lines();
        assert_eq!(lines, ["sub/", expected, "b.rs", "c.rs"], "{keys}");
        test.assert_markers_folded();
        if expected != "a.rs" {
            test.keys("u ctrl-r");
            assert_eq!(test.lines()[1], expected, "redo of {keys}");
            test.keys("u");
        }
        assert_eq!(test.lines(), LISTED, "one undo after {keys}");
        test.assert_markers_folded();
        assert!(!test.is_dirty(), "{keys}");
        test.keys("0");
    }
}

#[gpui::test]
async fn test_line_deletions_still_remove_entries(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    for (keys, expected) in [
        ("d d", &["sub/", "b.rs", "c.rs"][..]),
        ("d j", &["sub/", "c.rs"]),
        ("shift-v d", &["sub/", "b.rs", "c.rs"]),
        ("shift-v j d", &["sub/", "c.rs"]),
    ] {
        test.keys(keys);
        assert_eq!(test.lines(), expected, "{keys}");
        test.keys("u");
        assert_eq!(test.lines(), LISTED, "one undo after {keys}");
        test.keys("k k k j");
    }

    test.keys("d d p");
    assert_eq!(test.lines(), ["sub/", "b.rs", "a.rs", "c.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_joined_lines_are_a_problem(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("shift-j");
    assert_eq!(test.lines().len(), 3);
    test.save();
    assert!(test.review().is_none());
    test.assert_nothing_prompted();
    assert_eq!(test.toasts().len(), 1);
    assert_eq!(test.files(), UNTOUCHED);
    test.keys("u");
    assert_eq!(test.lines(), LISTED);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_saving_with_colon_w(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d");
    test.keys(": w enter");
    assert_eq!(test.reviewed(), ["Move to trash (1)", "Move to trash a.rs"]);
    test.keys("n");
    test.assert_nothing_prompted();
    assert_eq!(test.files(), UNTOUCHED);
    assert!(test.is_dirty());

    test.keys(": w enter");
    test.confirm();
    test.assert_nothing_prompted();
    assert_eq!(test.trashed(), ["a.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_colon_w_still_saves_files(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_file(path!("/project/a.rs")).await;
    test.keys("shift-a x escape");
    test.keys(": w enter");
    assert_eq!(test.content("a.rs").await.trim_end(), "ax");
    test.keys("shift-a y escape");
    test.keys(": w ! enter");
    assert_eq!(test.content("a.rs").await.trim_end(), "axy");
}

#[gpui::test]
async fn test_cancelling_the_review_keeps_a_closing_tab(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d");
    test.keys(": w q enter");
    assert!(test.review().is_some(), "no review opened");
    test.keys("n");
    // The pane asks whether to close anyway.
    test.cx.simulate_prompt_answer("Cancel");
    test.cx.run_until_parked();
    assert_eq!(test.lines(), ["sub/", "b.rs", "c.rs"]);
    assert_eq!(test.files(), UNTOUCHED);
}

#[gpui::test]
async fn test_copying(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("y y p c c");
    test.cx.simulate_input("copy.rs");
    test.keys("escape");
    test.assert_markers_folded();
    test.save();
    assert_eq!(test.reviewed(), ["Copy a.rs → copy.rs"]);
    test.confirm();
    assert_eq!(
        test.files(),
        ["a.rs", "b.rs", "c.rs", "copy.rs", "sub/inner.rs"]
    );
    assert_eq!(test.content("copy.rs").await, "a");
}

#[gpui::test]
async fn test_moving_between_folders(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d g g enter p");
    assert_eq!(test.tab_title(), "sub/");
    assert_eq!(test.lines(), ["inner.rs", "a.rs"]);
    test.assert_markers_folded();

    // Both folders keep their edits.
    test.keys("-");
    assert_eq!(test.lines(), ["sub/", "b.rs", "c.rs"]);
    test.keys("enter");
    assert_eq!(test.lines(), ["inner.rs", "a.rs"]);

    test.save();
    assert_eq!(test.reviewed(), ["Move a.rs → sub/a.rs"]);
    test.confirm();
    assert_eq!(test.files(), ["b.rs", "c.rs", "sub/a.rs", "sub/inner.rs"]);
    assert_eq!(test.content("sub/a.rs").await, "a");
    assert!(test.trashed().is_empty());
}

#[gpui::test]
async fn test_creating(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    for name in ["new.rs", "dir/file", "empty/"] {
        test.keys("shift-g o");
        test.cx.simulate_input(name);
        test.keys("escape");
    }
    test.keys("enter");
    assert_eq!(test.toasts().len(), 1, "new entries can't be opened yet");

    test.save();
    assert_eq!(
        test.reviewed(),
        [
            "Create new.rs",
            "Create folder dir/",
            "Create dir/file",
            "Create folder empty/",
        ]
    );
    test.confirm();
    assert_eq!(
        test.files(),
        ["a.rs", "b.rs", "c.rs", "dir/file", "new.rs", "sub/inner.rs"]
    );
    assert!(test.fs.is_dir(Path::new(path!("/project/empty"))).await);
    assert_eq!(
        test.lines(),
        ["dir/", "empty/", "sub/", "a.rs", "b.rs", "c.rs", "new.rs"]
    );
}

#[gpui::test]
async fn test_problems_stop_the_save(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("y y p");
    assert!(test.is_dirty());
    test.save();
    assert!(test.review().is_none());
    assert_eq!(test.toasts().len(), 1);
    test.assert_nothing_prompted();

    test.keys("y y p");
    test.save();
    let problems = test.reviewed();
    assert_eq!(problems.len(), 2);
    assert!(
        problems[0].starts_with("project/, line 3: two results"),
        "{problems:?}"
    );
    test.keys("y");
    assert_eq!(test.files(), UNTOUCHED);
}

#[gpui::test]
async fn test_failures_keep_the_rest(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    // Trashes `sub` and `a.rs`, renames `b.rs` and creates a file.
    test.keys("g g d d d d c c");
    test.cx.simulate_input("renamed.rs");
    test.keys("escape o");
    test.cx.simulate_input("new.rs");
    test.keys("escape");
    test.fs
        .set_remove_dir_error(path!("/project/sub"), "the trash is full".into());

    test.save();
    test.confirm();
    test.assert_nothing_prompted();
    assert_eq!(test.files(), UNTOUCHED);
    assert!(test.trashed().is_empty());
    assert_eq!(test.toasts().len(), 1);

    test.fs.clear_remove_dir_error(path!("/project/sub"));
    test.save();
    assert_eq!(
        test.reviewed(),
        [
            "Move to trash (2)",
            "Move to trash sub/ and everything in it",
            "Move to trash a.rs",
            "Other changes (2)",
            "Rename b.rs → renamed.rs",
            "Create new.rs",
        ]
    );
    // The rename fails, because the file is gone although the worktree doesn't know yet.
    test.keys("n");
    test.assert_nothing_prompted();
    test.fs.pause_events();
    test.fs
        .remove_file(Path::new(path!("/project/b.rs")), Default::default())
        .await
        .unwrap();
    test.save();
    test.confirm();
    test.assert_nothing_prompted();
    let mut trashed = test.trashed();
    trashed.sort();
    assert_eq!(trashed, ["a.rs", "sub"]);
    assert_eq!(test.files(), ["c.rs"]);
    assert_eq!(test.lines(), ["renamed.rs", "new.rs", "c.rs"]);

    test.fs
        .insert_file(path!("/project/b.rs"), b"b".to_vec())
        .await;
    test.fs.unpause_events_and_flush();
    test.cx.run_until_parked();
    test.save();
    assert_eq!(
        test.reviewed(),
        ["Rename b.rs → renamed.rs", "Create new.rs"]
    );
    test.confirm();
    assert_eq!(test.files(), ["c.rs", "new.rs", "renamed.rs"]);
    assert!(!test.is_dirty());
}

#[gpui::test]
async fn test_applied_copies_and_creations_are_not_repeated(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("y y p c c");
    test.cx.simulate_input("copy.rs");
    test.keys("escape o");
    test.cx.simulate_input("new.rs");
    test.keys("escape shift-g c c");
    test.cx.simulate_input("renamed.rs");
    test.keys("escape");
    test.fs.pause_events();
    test.fs
        .remove_file(Path::new(path!("/project/c.rs")), Default::default())
        .await
        .unwrap();
    test.save();
    test.confirm();
    test.assert_nothing_prompted();
    assert_eq!(
        test.files(),
        ["a.rs", "b.rs", "copy.rs", "new.rs", "sub/inner.rs"]
    );
    test.assert_markers_folded();

    test.fs
        .insert_file(path!("/project/c.rs"), b"c".to_vec())
        .await;
    test.fs.unpause_events_and_flush();
    test.cx.run_until_parked();
    test.save();
    assert_eq!(test.reviewed(), ["Rename c.rs → renamed.rs"]);
}

#[gpui::test]
async fn test_target_that_appears_during_the_review(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("c c");
    test.cx.simulate_input("z.rs");
    test.keys("escape");
    test.save();
    test.fs
        .insert_file(path!("/project/z.rs"), b"precious".to_vec())
        .await;
    test.cx.run_until_parked();
    test.confirm();
    test.assert_nothing_prompted();
    assert_eq!(test.toasts().len(), 1);
    assert_eq!(test.content("z.rs").await, "precious");
    assert_eq!(test.content("a.rs").await, "a");
}

#[gpui::test]
async fn test_target_that_the_worktree_does_not_know(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("o");
    test.cx.simulate_input("z.rs");
    test.keys("escape");
    test.fs.pause_events();
    test.fs
        .insert_file(path!("/project/z.rs"), b"precious".to_vec())
        .await;
    test.save();
    test.confirm();
    test.assert_nothing_prompted();
    assert_eq!(test.content("z.rs").await, "precious");
}

#[gpui::test]
async fn test_external_changes(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("j");
    assert_eq!(test.cursor(), ("b.rs".into(), 0));
    test.fs
        .insert_file(path!("/project/0.rs"), Vec::new())
        .await;
    test.cx.run_until_parked();
    assert_eq!(test.lines(), ["sub/", "0.rs", "a.rs", "b.rs", "c.rs"]);
    assert_eq!(test.cursor(), ("b.rs".into(), 0));
    assert!(!test.is_dirty());
    test.assert_markers_folded();

    test.keys("d d");
    test.fs
        .insert_file(path!("/project/1.rs"), Vec::new())
        .await;
    test.cx.run_until_parked();
    assert_eq!(test.lines(), ["sub/", "0.rs", "a.rs", "c.rs"]);
    test.save();
    assert_eq!(test.reviewed(), ["Move to trash (1)", "Move to trash b.rs"]);
}

#[gpui::test]
async fn test_discarding(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d g g enter d d");
    test.cx.dispatch_action(DiscardChanges);
    test.cx.run_until_parked();
    test.cx.simulate_prompt_answer("Cancel");
    test.cx.run_until_parked();
    assert!(test.is_dirty());

    test.cx.dispatch_action(DiscardChanges);
    test.cx.run_until_parked();
    test.cx.simulate_prompt_answer("Discard");
    test.cx.run_until_parked();
    assert!(!test.is_dirty());
    assert_eq!(test.lines(), ["inner.rs"]);
    test.keys("-");
    assert_eq!(test.lines(), ["sub/", "a.rs", "b.rs", "c.rs"]);
    assert_eq!(test.files(), UNTOUCHED);
}

#[gpui::test]
async fn test_closing(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.open_root().await;
    test.keys("d d");
    test.cx
        .dispatch_action(workspace::CloseActiveItem::default());
    test.cx.run_until_parked();
    test.cx.simulate_prompt_answer("Save");
    test.cx.run_until_parked();
    assert_eq!(test.files(), UNTOUCHED);
    test.confirm();
    assert_eq!(test.trashed(), ["a.rs"]);
    test.workspace.read_with(test.cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<FolderEditor>(cx).count(), 0);
    });

    test.cx.dispatch_action(OpenFolder);
    test.cx.run_until_parked();
    test.keys("g g j d d");
    test.cx
        .dispatch_action(workspace::CloseActiveItem::default());
    test.cx.run_until_parked();
    test.cx.simulate_prompt_answer("Don't Save");
    test.cx.run_until_parked();
    assert_eq!(test.files(), ["b.rs", "c.rs", "sub/inner.rs"]);
    test.workspace.read_with(test.cx, |workspace, cx| {
        assert_eq!(workspace.items_of_type::<FolderEditor>(cx).count(), 0);
    });
}

#[gpui::test]
async fn test_autosave_never_applies(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.cx.update(|_, cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.workspace.autosave = Some(settings::AutosaveSetting::OnFocusChange);
            });
        });
    });
    let view = test.open_root().await;
    test.keys("d d");
    test.open_file(path!("/project/b.rs")).await;
    assert!(test.review().is_none());
    assert_eq!(test.files(), UNTOUCHED);

    let project = test
        .workspace
        .read_with(test.cx, |workspace, _| workspace.project().clone());
    view.update_in(test.cx, |view, window, cx| {
        let options = SaveOptions {
            autosave: true,
            ..SaveOptions::default()
        };
        view.save(options, project, window, cx)
    })
    .await
    .unwrap();
    assert!(test.review().is_none());
    view.read_with(test.cx, |view, cx| assert!(view.is_dirty(cx)));
}

#[gpui::test]
async fn test_second_save_is_refused(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    let view = test.open_root().await;
    test.keys("d d");
    test.save();
    let project = test
        .workspace
        .read_with(test.cx, |workspace, _| workspace.project().clone());
    let second = view.update_in(test.cx, |view, window, cx| {
        view.save(SaveOptions::default(), project, window, cx)
    });
    assert!(second.await.is_err());
    test.confirm();
    assert_eq!(test.trashed(), ["a.rs"]);
}

#[gpui::test]
async fn test_hidden_ignored_and_unloaded_folders(cx: &mut TestAppContext) {
    let tree = json!({
        ".git": {},
        ".gitignore": "ignored\n",
        ".hidden": "",
        "ignored": { "deep": { "kept.rs": "kept" } },
        "a.rs": "a",
    });
    let mut test = setup(tree, cx).await;
    test.open_root().await;
    // `.git` is excluded from the project.
    assert_eq!(test.lines(), ["ignored/", ".gitignore", ".hidden", "a.rs"]);

    // Moving into a folder that was never scanned finds what is in it.
    test.keys("shift-g o");
    test.cx.simulate_input("ignored/deep/kept.rs");
    test.keys("escape");
    test.save();
    test.confirm();
    assert_eq!(test.content("ignored/deep/kept.rs").await, "kept");
    test.save();
    assert!(test.review().is_none());
    test.assert_nothing_prompted();
    test.keys("d d");

    test.keys("g g enter");
    assert_eq!(test.tab_title(), "ignored/");
    assert_eq!(test.lines(), ["deep/"]);
    test.keys("enter");
    assert_eq!(test.lines(), ["kept.rs"]);
}

#[gpui::test]
async fn test_two_tabs(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    let first = test.open_root().await;
    test.keys("y y");
    test.workspace.update_in(test.cx, |workspace, window, cx| {
        let pane = workspace.active_pane().clone();
        let new_pane = workspace.split_pane(pane, SplitDirection::Right, window, cx);
        window.focus(&new_pane.focus_handle(cx), cx);
    });
    test.cx.run_until_parked();
    test.open_file(path!("/project/sub/inner.rs")).await;
    test.keys("-");
    let second = test.folder_editor();
    assert_ne!(first.entity_id(), second.entity_id());
    test.keys("p");
    test.assert_markers_folded();
    test.save();
    assert_eq!(test.reviewed(), ["Copy a.rs → sub/a.rs"]);
    test.confirm();
    assert_eq!(
        test.files(),
        ["a.rs", "b.rs", "c.rs", "sub/a.rs", "sub/inner.rs"]
    );
}

#[gpui::test]
async fn test_case_only_rename(cx: &mut TestAppContext) {
    let mut test = setup(tree(), cx).await;
    test.fs.set_case_sensitive(false);
    let project = test
        .workspace
        .read_with(test.cx, |workspace, _| workspace.project().clone());
    let worktree = project.update(test.cx, |project, cx| {
        let id = project.worktrees(cx).next().unwrap().read(cx).id();
        project.remove_worktree(id, cx);
        project.create_worktree(path!("/project"), true, cx)
    });
    worktree.await.unwrap();
    test.cx.run_until_parked();
    test.open_root().await;
    test.keys("c c");
    test.cx.simulate_input("A.rs");
    test.keys("escape");
    test.save();
    assert_eq!(test.reviewed(), ["Rename a.rs → A.rs"]);
    test.confirm();
    assert!(!test.cx.has_pending_prompt());
    assert_eq!(test.files(), ["A.rs", "b.rs", "c.rs", "sub/inner.rs"]);
}
