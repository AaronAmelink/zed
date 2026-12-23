use std::{path::Path, sync::Arc};

use editor::{Addon as _, actions::ToggleBookmark};
use gpui::{Entity, TestAppContext, UpdateGlobal as _};
use indoc::indoc;
use picker::Picker;
use settings::SettingsStore;

use super::*;
use crate::{
    VimAddon,
    state::{MarksState, MarksViewDelegate, Mode, Operator, SerializedMark},
    test::VimTestContext,
};

fn labels(cx: &mut VimTestContext) -> Vec<(u32, String)> {
    cx.run_until_parked();
    cx.update_editor(|editor, window, cx| {
        let snapshot = editor.snapshot(window, cx);
        let end = DisplayRow(snapshot.max_point().row().0 + 1);
        editor
            .addon::<VimAddon>()
            .unwrap()
            .gutter_labels(editor, &snapshot, DisplayRow(0)..end, cx)
            .into_iter()
            .map(|label| (label.row.0, label.text.to_string()))
            .collect()
    })
}

fn expected(labels: &[(u32, &str)]) -> Vec<(u32, String)> {
    labels
        .iter()
        .map(|(row, text)| (*row, text.to_string()))
        .collect()
}

fn command(cx: &mut VimTestContext, keystrokes: &str) {
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

fn is_drawn(cx: &mut VimTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

#[test]
fn test_mark_labels() {
    let labels = mark_labels([
        (DisplayRow(4), 'b'),
        (DisplayRow(1), 'A'),
        (DisplayRow(1), 'c'),
        (DisplayRow(1), 'a'),
        (DisplayRow(1), 'a'),
    ])
    .into_iter()
    .map(|label| {
        (
            label.row.0,
            label.text.to_string(),
            label.tooltip.to_string(),
        )
    })
    .collect::<Vec<_>>();

    assert_eq!(
        labels,
        [
            (1, "a+".to_string(), "Marks a, c, A".to_string()),
            (4, "b".to_string(), "Mark b".to_string()),
        ]
    );
}

#[gpui::test]
async fn test_set_moved_and_deleted_marks(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state(
        indoc! {"
            oneˇ
            two
            three"},
        Mode::Normal,
    );
    assert_eq!(labels(&mut cx), expected(&[]));
    assert!(!is_drawn(&mut cx, "gutter-label-a"));

    cx.simulate_keystrokes("m a");
    assert_eq!(cx.active_operator(), None);
    assert!(is_drawn(&mut cx, "gutter-label-a"));

    cx.simulate_keystrokes("j m shift-a m b m .");
    assert_eq!(labels(&mut cx), expected(&[(0, "a"), (1, "b+")]));
    assert!(is_drawn(&mut cx, "gutter-label-b+"));

    cx.simulate_keystrokes("g g shift-o z escape");
    assert_eq!(labels(&mut cx), expected(&[(1, "a"), (2, "b+")]));

    cx.simulate_keystrokes("j x");
    assert_eq!(labels(&mut cx), expected(&[(1, "a"), (2, "b+")]));
    cx.simulate_keystrokes("c c n e w escape");
    assert_eq!(labels(&mut cx), expected(&[(1, "a"), (2, "b+")]));

    cx.simulate_keystrokes("d d");
    assert_eq!(labels(&mut cx), expected(&[(1, "b+")]));
    cx.simulate_keystrokes("u");
    assert_eq!(labels(&mut cx), expected(&[(1, "a"), (2, "b+")]));

    command(&mut cx, ": d e l m space b");
    assert_eq!(labels(&mut cx), expected(&[(1, "a"), (2, "A")]));
    command(&mut cx, ": d e l m !");
    assert_eq!(labels(&mut cx), expected(&[(2, "A")]));
    assert!(!is_drawn(&mut cx, "gutter-label-a"));
}

#[gpui::test]
async fn test_mark_on_deleted_last_line(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state(
        indoc! {"
            one
            twˇo"},
        Mode::Normal,
    );
    cx.simulate_keystrokes("m a");
    assert_eq!(labels(&mut cx), expected(&[(1, "a")]));

    cx.simulate_keystrokes("d d");
    assert_eq!(labels(&mut cx), expected(&[]));
}

fn marks_state_and_file_path(cx: &mut VimTestContext) -> (Entity<MarksState>, Arc<Path>) {
    cx.update_editor(|editor, _, cx| {
        let marks_state = cx.global::<VimGlobals>().marks.values().next().cloned();
        let buffer = editor.buffer().read(cx).as_singleton().unwrap();
        let file = buffer.read(cx).file().unwrap().as_local().unwrap();
        (marks_state.unwrap(), file.abs_path(cx).into())
    })
}

fn stored_mark(name: &str, path: &Arc<Path>, row: u32) -> SerializedMark {
    SerializedMark {
        path: path.clone(),
        name: name.to_string(),
        points: vec![Point::new(row, 0)],
    }
}

fn finish_reading_database(
    cx: &mut VimTestContext,
    marks_state: &Entity<MarksState>,
    marks: Vec<SerializedMark>,
    global_mark_paths: Vec<(String, Arc<Path>)>,
) {
    cx.update(|_, cx| {
        marks_state.update(cx, |marks_state, cx| {
            marks_state.loaded(marks, global_mark_paths, cx)
        })
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn test_marks_load_for_an_open_file(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state(
        indoc! {"
            ˇone
            two
            three"},
        Mode::Normal,
    );
    let (marks_state, path) = marks_state_and_file_path(&mut cx);

    finish_reading_database(
        &mut cx,
        &marks_state,
        vec![stored_mark("a", &path, 2), stored_mark("B", &path, 1)],
        vec![("B".to_string(), path.clone())],
    );
    assert_eq!(labels(&mut cx), expected(&[(1, "B"), (2, "a")]));

    cx.simulate_keystrokes("' a");
    cx.assert_state(
        indoc! {"
            one
            two
            ˇthree"},
        Mode::Normal,
    );
    cx.simulate_keystrokes("' shift-b");
    cx.assert_state(
        indoc! {"
            one
            ˇtwo
            three"},
        Mode::Normal,
    );

    cx.simulate_keystrokes("g g shift-o escape");
    assert_eq!(labels(&mut cx), expected(&[(2, "B"), (3, "a")]));
}

#[gpui::test]
async fn test_marks_set_before_loading_win(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state(
        indoc! {"
            ˇone
            two
            three"},
        Mode::Normal,
    );
    cx.simulate_keystrokes("m a m shift-a");
    let (marks_state, path) = marks_state_and_file_path(&mut cx);
    let other_path: Arc<Path> = Path::new(util::path!("/other.rs")).into();

    finish_reading_database(
        &mut cx,
        &marks_state,
        vec![
            stored_mark("a", &path, 2),
            stored_mark("b", &path, 1),
            stored_mark("A", &other_path, 0),
        ],
        vec![("A".to_string(), other_path.clone())],
    );
    assert_eq!(labels(&mut cx), expected(&[(0, "a+"), (1, "b")]));

    for jump in ["' a", "' shift-a"] {
        cx.simulate_keystrokes("j j");
        cx.simulate_keystrokes(jump);
        cx.assert_state(
            indoc! {"
                ˇone
                two
                three"},
            Mode::Normal,
        );
    }
}

#[gpui::test]
async fn test_bookmark_takes_the_slot(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state("oˇne", Mode::Normal);
    cx.simulate_keystrokes("m a");
    assert!(is_drawn(&mut cx, "gutter-label-a"));

    cx.dispatch_action(ToggleBookmark);
    assert!(!is_drawn(&mut cx, "gutter-label-a"));

    cx.dispatch_action(ToggleBookmark);
    assert!(is_drawn(&mut cx, "gutter-label-a"));
}

#[gpui::test]
async fn test_setting_and_vim_mode_off(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    cx.set_state("oˇne", Mode::Normal);
    cx.simulate_keystrokes("m a");

    let set_shown = |cx: &mut VimTestContext, shown: bool| {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.vim.get_or_insert_default().show_marks_in_gutter = Some(shown);
                });
            })
        });
    };
    set_shown(&mut cx, false);
    assert!(!is_drawn(&mut cx, "gutter-label-a"));
    set_shown(&mut cx, true);
    assert!(is_drawn(&mut cx, "gutter-label-a"));

    cx.disable_vim();
    assert!(!is_drawn(&mut cx, "gutter-label-a"));
}

#[gpui::test]
async fn test_m_l_opens_the_marks_list(cx: &mut TestAppContext) {
    let mut cx = VimTestContext::new(cx, true).await;
    let is_list_open = |cx: &mut VimTestContext| {
        cx.run_until_parked();
        cx.workspace(|workspace, _, cx| {
            workspace
                .active_modal::<Picker<MarksViewDelegate>>(cx)
                .is_some()
        })
    };

    for (state, mode) in [("oˇne", Mode::Normal), ("«oneˇ»", Mode::Visual)] {
        cx.set_state(state, mode);
        cx.simulate_keystrokes("m l");
        assert!(is_list_open(&mut cx));
        assert_eq!(cx.active_operator(), None);
        cx.simulate_keystrokes("escape");
        assert!(!is_list_open(&mut cx));
    }

    cx.set_state("oˇne", Mode::Normal);
    cx.simulate_keystrokes("m");
    assert_eq!(cx.active_operator(), Some(Operator::Mark));
    cx.simulate_keystrokes("a");
    assert_eq!(cx.active_operator(), None);
    assert_eq!(labels(&mut cx), expected(&[(0, "a")]));

    cx.enable_helix();
    cx.set_state("oˇne", Mode::HelixNormal);
    cx.simulate_keystrokes("m l");
    assert!(!is_list_open(&mut cx));
}
