use gpui::TestAppContext;
use indoc::indoc;

use super::*;
use crate::test::VimTestContext;

async fn new_context(cx: &mut TestAppContext) -> VimTestContext {
    VimTestContext::new(cx, true).await
}

fn open_list(cx: &mut VimTestContext) {
    cx.dispatch_action(ToggleRegistersView);
    cx.run_until_parked();
}

fn filter(cx: &mut VimTestContext, query: &str) {
    cx.simulate_input(query);
    cx.run_until_parked();
}

fn with_delegate<T>(
    cx: &mut VimTestContext,
    read: impl FnOnce(&RegisterListDelegate) -> T + 'static,
) -> T {
    cx.workspace(|workspace, _, cx| {
        let list = workspace.active_modal::<RegisterList>(cx).unwrap();
        read(&list.read(cx).picker.read(cx).delegate)
    })
}

fn rows(cx: &mut VimTestContext) -> Vec<String> {
    with_delegate(cx, |delegate| {
        delegate
            .matches
            .iter()
            .map(|row| match row {
                RegisterRow::Register { name, register } => format!("{name}:{}", register.text),
                RegisterRow::RecentYanksHeader => "recent".to_string(),
                RegisterRow::RecentYank(register) => register.text.to_string(),
            })
            .collect()
    })
}

fn recent_yanks(cx: &mut VimTestContext) -> Vec<String> {
    let rows = rows(cx);
    match rows.iter().position(|row| row == "recent") {
        Some(header) => rows[header + 1..].to_vec(),
        None => Vec::new(),
    }
}

fn is_open(cx: &mut VimTestContext) -> bool {
    cx.workspace(|workspace, _, cx| workspace.active_modal::<RegisterList>(cx).is_some())
}

fn clipboard_text(cx: &mut VimTestContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

/// Puts `alpha` into register `a`, leaving the cursor on `beta`.
fn yank_alpha(cx: &mut VimTestContext) {
    cx.set_state("ˇalpha beta", Mode::Normal);
    cx.simulate_keystrokes("\" a y i w w");
}

#[gpui::test]
async fn test_recent_yanks(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    cx.set_state("ˇalpha beta gamma delta", Mode::Normal);
    cx.simulate_keystrokes("y i w w y i w w y i w w \" _ y i w d i w");

    cx.simulate_keystrokes(": r e g");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    assert!(rows(&mut cx).contains(&"0:gamma".to_string()));
    assert_eq!(recent_yanks(&mut cx), ["beta", "alpha"]);
}

#[gpui::test]
async fn test_filtering_and_moving(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    cx.set_state("ˇalpha beta", Mode::Normal);
    cx.simulate_keystrokes("\" a y i w w y i w");

    open_list(&mut cx);
    let all_rows = rows(&mut cx);
    let header = all_rows.iter().position(|row| row == "recent").unwrap();
    for _ in 1..header {
        cx.simulate_keystrokes("down");
    }
    assert_eq!(
        with_delegate(&mut cx, |delegate| delegate.selected_index),
        header - 1
    );
    cx.simulate_keystrokes("ctrl-n");
    assert_eq!(
        with_delegate(&mut cx, |delegate| delegate.selected_index),
        header + 1
    );
    cx.simulate_keystrokes("ctrl-p");
    assert_eq!(
        with_delegate(&mut cx, |delegate| delegate.selected_index),
        header - 1
    );
    cx.simulate_keystrokes("up");
    assert_eq!(
        with_delegate(&mut cx, |delegate| delegate.selected_index),
        header - 2
    );

    filter(&mut cx, "a");
    assert_eq!(rows(&mut cx)[0], "a:alpha");
    assert_eq!(
        with_delegate(&mut cx, |delegate| delegate.selected_index),
        0
    );

    filter(&mut cx, "zzz");
    assert!(rows(&mut cx).is_empty());
    cx.simulate_keystrokes("backspace backspace backspace backspace");
    filter(&mut cx, "LPH");
    assert_eq!(rows(&mut cx), ["a:alpha", "recent", "alpha"]);

    cx.simulate_keystrokes("escape");
    assert!(!is_open(&mut cx));
}

#[gpui::test]
async fn test_paste_after_and_before(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    yank_alpha(&mut cx);
    let clipboard = clipboard_text(&mut cx);

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("enter");
    cx.assert_state("alpha balphˇaeta", Mode::Normal);
    assert!(!is_open(&mut cx));
    assert_eq!(clipboard_text(&mut cx), clipboard);

    cx.simulate_keystrokes("u");
    cx.assert_state("alpha ˇbeta", Mode::Normal);

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("shift-enter");
    cx.assert_state("alpha alphˇabeta", Mode::Normal);

    cx.simulate_keystrokes("u 0 .");
    cx.run_until_parked();
    cx.assert_state("alphˇaalpha beta", Mode::Normal);
}

#[gpui::test]
async fn test_paste_recent_yank(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    cx.set_state("ˇalpha beta", Mode::Normal);
    cx.simulate_keystrokes("y i w w y i w $");

    open_list(&mut cx);
    filter(&mut cx, "alpha");
    assert_eq!(rows(&mut cx), ["recent", "alpha"]);
    cx.simulate_keystrokes("enter");

    cx.assert_state("alpha betaalphˇa", Mode::Normal);
    assert_eq!(clipboard_text(&mut cx).as_deref(), Some("beta"));
}

#[gpui::test]
async fn test_paste_linewise(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    cx.set_state(
        indoc! {"
            ˇone
            two"},
        Mode::Normal,
    );
    cx.simulate_keystrokes("\" a y y j");

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("enter");

    cx.assert_state(
        indoc! {"
            one
            two
            ˇone"},
        Mode::Normal,
    );
}

#[gpui::test]
async fn test_paste_over_selection(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    for (confirm, clipboard) in [("enter", "beta"), ("shift-enter", "other")] {
        yank_alpha(&mut cx);
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("other".into()));
        cx.set_state("alpha «betaˇ»", Mode::Visual);

        open_list(&mut cx);
        filter(&mut cx, "a");
        cx.simulate_keystrokes(confirm);

        cx.assert_state("alpha alphˇa", Mode::Normal);
        assert_eq!(clipboard_text(&mut cx).as_deref(), Some(clipboard));
    }
}

#[gpui::test]
async fn test_paste_in_insert_mode(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    yank_alpha(&mut cx);
    cx.set_state("xˇy", Mode::Insert);

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("enter");

    cx.assert_state("xalphaˇy", Mode::Insert);
}

#[gpui::test]
async fn test_paste_with_multiple_cursors(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    cx.set_state(
        indoc! {"
            ˇfoo x
            ˇbar x"},
        Mode::Normal,
    );
    cx.simulate_keystrokes("\" a y i w $");

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("enter");

    cx.assert_state(
        indoc! {"
            foo xfoˇo
            bar xbaˇr"},
        Mode::Normal,
    );
}

#[gpui::test]
async fn test_confirm_in_read_only_editor(cx: &mut TestAppContext) {
    let mut cx = new_context(cx).await;
    yank_alpha(&mut cx);
    cx.update_editor(|editor, _, _| editor.set_read_only(true));

    open_list(&mut cx);
    filter(&mut cx, "a");
    cx.simulate_keystrokes("enter");

    cx.assert_state("alpha ˇbeta", Mode::Normal);
    assert!(!is_open(&mut cx));
}
