use std::sync::Arc;

use editor::Editor;
use fs::Fs as _;
use gpui::{Entity, Focusable as _, TestAppContext, UpdateGlobal as _, VisualTestContext};
use project::{FakeFs, Project};
use serde_json::json;
use util::{path, paths::PathStyle, rel_path::rel_path};
use workspace::{AppState, MultiWorkspace, Workspace};

use super::*;
use crate::slot_store::{GlobalFileSlots, path_after_rename};

async fn init_test(cx: &mut TestAppContext) -> Arc<FakeFs> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        AppState::test(cx);
        editor::init(cx);
        init(cx);
        // Tests in one process would otherwise share their slots.
        cx.set_global(db::AppDatabase::test_new());
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/project"),
        json!({
            "src": { "a.rs": "a", "b.rs": "b" },
            "src2": { "a.rs": "other a" },
            "c.rs": "c",
            "d.rs": "d",
            "e.rs": "e",
            "f.rs": "f",
            "g.rs": "g",
            "h.rs": "h",
            "i.rs": "i",
            "j.rs": "j",
        }),
    )
    .await;
    fs.insert_tree(path!("/other"), json!({ "outside.rs": "outside" }))
        .await;
    fs
}

fn load_vim_keys(cx: &mut TestAppContext) {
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

async fn open_window<'a>(
    fs: &Arc<FakeFs>,
    roots: &[&str],
    cx: &'a mut TestAppContext,
) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    let roots = roots
        .iter()
        .map(|root| Path::new(*root))
        .collect::<Vec<_>>();
    let project = Project::test(fs.clone(), roots, cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    cx.run_until_parked();
    (workspace, cx)
}

async fn open(workspace: &Entity<Workspace>, path: &str, cx: &mut VisualTestContext) {
    workspace
        .update_in(cx, |workspace, window, cx| {
            let project_path = workspace
                .project()
                .read(cx)
                .find_project_path(path, cx)
                .unwrap();
            workspace.open_path(project_path, None, true, window, cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
}

fn pin(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
    let message = workspace.update_in(cx, pin_active_file);
    cx.run_until_parked();
    message
}

async fn open_and_pin(workspace: &Entity<Workspace>, paths: &[&str], cx: &mut VisualTestContext) {
    for path in paths {
        open(workspace, path, cx).await;
        pin(workspace, cx);
    }
}

fn slot(
    workspace: &Entity<Workspace>,
    number: usize,
    cx: &mut VisualTestContext,
) -> Option<String> {
    let message = workspace.update_in(cx, |workspace, window, cx| {
        open_slot(workspace, number, window, cx)
    });
    cx.run_until_parked();
    message
}

fn pinned(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    workspace.update(cx, |workspace, cx| {
        let Some(key) = ProjectKey::of(workspace.project().read(cx), cx) else {
            return Vec::new();
        };
        let slots = project_slots(workspace, &key, cx).unwrap();
        slots.read(cx).paths(&key).to_vec()
    })
}

fn active_path(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
    workspace.read_with(cx, |workspace, cx| {
        active_file_path(workspace, cx).map(|path| path.to_string_lossy().into_owned())
    })
}

fn assert_active_editor_focused(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
    workspace.update_in(cx, |workspace, window, cx| {
        let editor = workspace.active_item_as::<Editor>(cx).unwrap();
        assert!(editor.focus_handle(cx).is_focused(window));
    });
}

fn list(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<Entity<FileSlotList>> {
    workspace.read_with(cx, |workspace, cx| workspace.active_modal(cx))
}

fn selected(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> usize {
    let list = list(workspace, cx).unwrap();
    list.read_with(cx, |list, _| list.selected)
}

#[gpui::test]
async fn test_pinning(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    assert_eq!(
        pin(&workspace, cx).as_deref(),
        Some("This tab has no file to pin")
    );

    open(&workspace, path!("/project/src/a.rs"), cx).await;
    assert_eq!(
        pin(&workspace, cx).as_deref(),
        Some("Pinned a.rs to slot 1")
    );
    assert_eq!(
        pin(&workspace, cx).as_deref(),
        Some("a.rs is already in slot 1")
    );

    let others = [
        path!("/project/src/b.rs"),
        path!("/project/c.rs"),
        path!("/project/d.rs"),
        path!("/project/e.rs"),
        path!("/project/f.rs"),
        path!("/project/g.rs"),
        path!("/project/h.rs"),
        path!("/project/i.rs"),
    ];
    open_and_pin(&workspace, &others, cx).await;
    open(&workspace, path!("/project/j.rs"), cx).await;
    assert_eq!(
        pin(&workspace, cx).as_deref(),
        Some("All 9 slots are in use")
    );
    assert_eq!(pinned(&workspace, cx).len(), 9);

    cx.dispatch_action(PinFile);
    cx.dispatch_action(PinFile);
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(
            workspace.notification_ids(),
            [NotificationId::unique::<FileSlotToast>()]
        );
    });
}

#[gpui::test]
async fn test_without_a_folder(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, cx) = open_window(&fs, &[], cx).await;
    assert_eq!(pin(&workspace, cx).as_deref(), Some(NO_FOLDER_MESSAGE));
    assert_eq!(slot(&workspace, 1, cx).as_deref(), Some(NO_FOLDER_MESSAGE));
    cx.dispatch_action(ToggleList);
    assert!(list(&workspace, cx).is_none());
}

#[gpui::test]
async fn test_keys_with_vim_mode(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    load_vim_keys(cx);
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    open(&workspace, path!("/project/src/a.rs"), cx).await;
    cx.simulate_keystrokes("alt-shift-p");
    open(&workspace, path!("/project/src/b.rs"), cx).await;
    cx.simulate_keystrokes("alt-shift-p");

    cx.simulate_keystrokes("ctrl-1");
    cx.run_until_parked();
    assert_eq!(
        active_path(&workspace, cx).as_deref(),
        Some(path!("/project/src/a.rs"))
    );
    assert_active_editor_focused(&workspace, cx);

    cx.simulate_keystrokes("i ctrl-2");
    cx.run_until_parked();
    assert_eq!(
        active_path(&workspace, cx).as_deref(),
        Some(path!("/project/src/b.rs"))
    );
    assert_active_editor_focused(&workspace, cx);

    cx.simulate_keystrokes("alt-shift-s");
    assert!(list(&workspace, cx).is_some());
    cx.simulate_keystrokes("alt-shift-s");
    assert!(list(&workspace, cx).is_none());
}

#[gpui::test]
async fn test_opening_slots(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    open_and_pin(
        &workspace,
        &[path!("/project/src/a.rs"), path!("/project/src/b.rs")],
        cx,
    )
    .await;

    for number in [0, 3, 10] {
        assert_eq!(
            slot(&workspace, number, cx),
            Some(format!("Slot {number} is empty"))
        );
    }

    // Already open, as a preview tab.
    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
    pane.update_in(cx, |pane, window, cx| {
        let item_id = pane.items().next().unwrap().item_id();
        pane.replace_preview_item_id(item_id, window, cx);
        assert_eq!(pane.preview_item_id(), Some(item_id));
    });
    assert_eq!(slot(&workspace, 1, cx), None);
    assert_eq!(
        active_path(&workspace, cx).as_deref(),
        Some(path!("/project/src/a.rs"))
    );
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.items_len(), 2);
        assert_eq!(pane.preview_item_id(), None);
    });

    pane.update_in(cx, |pane, window, cx| {
        pane.close_all_items(&Default::default(), window, cx)
    })
    .await
    .unwrap();
    assert_eq!(slot(&workspace, 2, cx), None);
    assert_eq!(
        active_path(&workspace, cx).as_deref(),
        Some(path!("/project/src/b.rs"))
    );
    pane.read_with(cx, |pane, _| assert_eq!(pane.preview_item_id(), None));
    assert_active_editor_focused(&workspace, cx);
}

#[gpui::test]
async fn test_file_outside_the_project_and_deleted_file(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                path!("/other/outside.rs").into(),
                workspace::OpenOptions {
                    visible: Some(workspace::OpenVisible::None),
                    ..Default::default()
                },
                window,
                cx,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        pin(&workspace, cx).as_deref(),
        Some("Pinned outside.rs to slot 1")
    );

    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
    pane.update_in(cx, |pane, window, cx| {
        pane.close_all_items(&Default::default(), window, cx)
    })
    .await
    .unwrap();
    cx.run_until_parked();
    assert_eq!(slot(&workspace, 1, cx), None);
    assert_eq!(
        active_path(&workspace, cx).as_deref(),
        Some(path!("/other/outside.rs"))
    );

    pane.update_in(cx, |pane, window, cx| {
        pane.close_all_items(&Default::default(), window, cx)
    })
    .await
    .unwrap();
    fs.remove_file(Path::new(path!("/other/outside.rs")), Default::default())
        .await
        .unwrap();
    cx.run_until_parked();
    assert_eq!(slot(&workspace, 1, cx), None);
    pane.read_with(cx, |pane, _| assert_eq!(pane.items_len(), 0));
    workspace.read_with(cx, |workspace, _| {
        assert!(
            workspace
                .notification_ids()
                .contains(&NotificationId::unique::<String>())
        );
    });
    assert_eq!(pinned(&workspace, cx), [path!("/other/outside.rs")]);
}

#[gpui::test]
async fn test_list_keys(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    load_vim_keys(cx);
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    let [c, d, e, f] = [
        path!("/project/c.rs"),
        path!("/project/d.rs"),
        path!("/project/e.rs"),
        path!("/project/f.rs"),
    ];
    open_and_pin(&workspace, &[c, d, e, f], cx).await;
    open(&workspace, d, cx).await;

    cx.simulate_keystrokes("alt-shift-s");
    assert_eq!(selected(&workspace, cx), 1);
    for (keys, expected) in [
        ("j", 2),
        ("k", 1),
        ("g g", 0),
        ("k", 3),
        ("j", 0),
        ("shift-g", 3),
        ("down", 0),
        ("up", 3),
    ] {
        cx.simulate_keystrokes(keys);
        assert_eq!(selected(&workspace, cx), expected, "after {keys}");
    }

    // No wrapping at the ends.
    cx.simulate_keystrokes("shift-j");
    assert_eq!(pinned(&workspace, cx), [c, d, e, f]);
    cx.simulate_keystrokes("g g shift-k");
    assert_eq!(pinned(&workspace, cx), [c, d, e, f]);

    cx.simulate_keystrokes("shift-j");
    assert_eq!(pinned(&workspace, cx), [d, c, e, f]);
    assert_eq!(selected(&workspace, cx), 1);
    cx.simulate_keystrokes("shift-k");
    assert_eq!(pinned(&workspace, cx), [c, d, e, f]);
    assert_eq!(selected(&workspace, cx), 0);
    cx.simulate_keystrokes("alt-down");
    assert_eq!(pinned(&workspace, cx), [d, c, e, f]);
    cx.simulate_keystrokes("alt-up");
    assert_eq!(pinned(&workspace, cx), [c, d, e, f]);

    cx.simulate_keystrokes("j d d");
    assert_eq!(pinned(&workspace, cx), [c, e, f]);
    assert_eq!(selected(&workspace, cx), 1);
    cx.simulate_keystrokes("shift-g x");
    assert_eq!(pinned(&workspace, cx), [c, e]);
    assert_eq!(selected(&workspace, cx), 1);
    cx.simulate_keystrokes("delete");
    assert_eq!(pinned(&workspace, cx), [c]);
    cx.simulate_keystrokes("backspace");
    assert!(pinned(&workspace, cx).is_empty());
    assert_eq!(selected(&workspace, cx), 0);
    cx.simulate_keystrokes("j k shift-g enter");
    assert!(list(&workspace, cx).is_some());
    cx.simulate_keystrokes("q");
    assert!(list(&workspace, cx).is_none());

    open_and_pin(&workspace, &[c, d], cx).await;
    for (keys, expected) in [
        ("g g l", c),
        ("shift-g o", d),
        ("g g enter", c),
        ("2", d),
        ("1", c),
        ("ctrl-2", d),
    ] {
        cx.simulate_keystrokes("alt-shift-s");
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        assert!(list(&workspace, cx).is_none(), "after {keys}");
        assert_eq!(
            active_path(&workspace, cx).as_deref(),
            Some(expected),
            "after {keys}"
        );
        assert_active_editor_focused(&workspace, cx);
    }

    cx.simulate_keystrokes("alt-shift-s 9");
    assert!(list(&workspace, cx).is_none());
    cx.simulate_keystrokes("alt-shift-s escape");
    assert!(list(&workspace, cx).is_none());
}

#[gpui::test]
async fn test_slots_survive_a_restart_and_belong_to_one_folder(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, window) = open_window(&fs, &[path!("/project")], cx).await;
    open_and_pin(
        &workspace,
        &[path!("/project/c.rs"), path!("/project/d.rs")],
        window,
    )
    .await;

    cx.update(|cx| cx.remove_global::<GlobalFileSlots>());
    let (workspace, window) = open_window(&fs, &[path!("/project")], cx).await;
    assert_eq!(
        pinned(&workspace, window),
        [path!("/project/c.rs"), path!("/project/d.rs")]
    );

    let (workspace, window) = open_window(&fs, &[path!("/other")], cx).await;
    assert!(pinned(&workspace, window).is_empty());
}

#[gpui::test]
async fn test_windows_of_one_project_share_slots(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (first, window) = open_window(&fs, &[path!("/project")], cx).await;
    let mut first_window = window.clone();
    let (second, second_window) = open_window(&fs, &[path!("/project")], cx).await;
    assert!(pinned(&second, second_window).is_empty());

    open_and_pin(&first, &[path!("/project/c.rs")], &mut first_window).await;
    assert_eq!(pinned(&second, second_window), [path!("/project/c.rs")]);
}

#[gpui::test]
async fn test_slots_follow_renames(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, window) = open_window(&fs, &[path!("/project")], cx).await;
    open_and_pin(
        &workspace,
        &[
            path!("/project/src/a.rs"),
            path!("/project/src/b.rs"),
            path!("/project/src2/a.rs"),
        ],
        window,
    )
    .await;

    let rename = async |old: &str, new: &str, window: &mut VisualTestContext| {
        workspace
            .update(window, |workspace, cx| {
                workspace.project().update(cx, |project, cx| {
                    let worktree_id = project.visible_worktrees(cx).next().unwrap().read(cx).id();
                    let old_path = project::ProjectPath {
                        worktree_id,
                        path: rel_path(old).into(),
                    };
                    let entry_id = project.entry_for_path(&old_path, cx).unwrap().id;
                    project.rename_entry(entry_id, (worktree_id, rel_path(new)).into(), cx)
                })
            })
            .await
            .unwrap();
        window.run_until_parked();
    };

    rename("src/b.rs", "renamed.rs", window).await;
    assert_eq!(
        pinned(&workspace, window),
        [
            path!("/project/src/a.rs"),
            path!("/project/renamed.rs"),
            path!("/project/src2/a.rs"),
        ]
    );
    rename("src", "source", window).await;
    let expected = [
        path!("/project/source/a.rs"),
        path!("/project/renamed.rs"),
        path!("/project/src2/a.rs"),
    ];
    assert_eq!(pinned(&workspace, window), expected);

    cx.update(|cx| cx.remove_global::<GlobalFileSlots>());
    let (workspace, window) = open_window(&fs, &[path!("/project")], cx).await;
    assert_eq!(pinned(&workspace, window), expected);
}

#[gpui::test]
async fn test_slots_follow_a_renamed_project_folder(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, window) = open_window(&fs, &[path!("/project")], cx).await;
    open_and_pin(&workspace, &[path!("/project/c.rs")], window).await;

    workspace
        .update(window, |workspace, cx| {
            workspace.project().update(cx, |project, cx| {
                let worktree = project.visible_worktrees(cx).next().unwrap();
                let worktree = worktree.read(cx);
                let entry_id = worktree.root_entry().unwrap().id;
                let new_path = (worktree.id(), rel_path("renamed")).into();
                project.rename_entry(entry_id, new_path, cx)
            })
        })
        .await
        .unwrap();
    window.run_until_parked();
    assert_eq!(pinned(&workspace, window), [path!("/renamed/c.rs")]);
}

#[gpui::test]
async fn test_corrupt_stored_value(cx: &mut TestAppContext) {
    let fs = init_test(cx).await;
    let (workspace, cx) = open_window(&fs, &[path!("/project")], cx).await;
    let key = workspace.read_with(cx, |workspace, cx| {
        ProjectKey::of(workspace.project().read(cx), cx).unwrap()
    });
    let store = cx.update(|_, cx| db::kvp::KeyValueStore::global(cx));
    let encoded_key = serde_json::to_string(&("", path!("/project"))).unwrap();
    store
        .scoped("file_slots")
        .write(encoded_key.clone(), "not a list".into())
        .await
        .unwrap();

    assert!(pinned(&workspace, cx).is_empty());
    open_and_pin(&workspace, &[path!("/project/c.rs")], cx).await;
    let slots = cx.update(|_, cx| FileSlots::global(cx));
    slots.read_with(cx, |slots, _| {
        assert_eq!(slots.paths(&key), [path!("/project/c.rs")])
    });
    assert_eq!(
        store.scoped("file_slots").read(&encoded_key).unwrap(),
        Some(json!([path!("/project/c.rs")]).to_string())
    );
}

#[test]
fn test_renamed_paths_match_whole_components() {
    let renamed = |path, old, new, path_style| {
        path_after_rename(path, Path::new(old), Path::new(new), path_style)
    };
    assert_eq!(
        renamed("/p/src/a", "/p/src", "/p/lib", PathStyle::Unix).as_deref(),
        Some("/p/lib/a")
    );
    assert_eq!(
        renamed("/p/src2/a", "/p/src", "/p/lib", PathStyle::Unix),
        None
    );
    assert_eq!(
        renamed("/p/src", "/p/src/", "/p/lib", PathStyle::Unix).as_deref(),
        Some("/p/lib")
    );
    assert_eq!(
        renamed(r"C:\p\src\a", r"C:\p\src", r"C:\p\lib", PathStyle::Windows).as_deref(),
        Some(r"C:\p\lib\a")
    );
    assert_eq!(
        renamed(r"C:\p\src2\a", r"C:\p\src", r"C:\p\lib", PathStyle::Windows),
        None
    );
}
