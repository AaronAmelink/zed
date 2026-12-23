use super::*;
use crate::{
    TerminalView,
    claude_jump::{attach_task, show_terminal},
    claude_launch::tests::init_claude_workspace,
    claude_session_store::{
        PollOutcome,
        tests::{FakeRunner, init_store, listed},
    },
    claude_sessions::{ListedSession, SessionKind},
    terminal_panel::TerminalPanel,
    tests::add_display_only_terminal,
};
use gpui::{Entity, TestAppContext, VisualTestContext};
use pretty_assertions::assert_eq;
use project::Project;
use std::{rc::Rc, time::Duration};
use task::{RevealTarget, SpawnInTerminal};
use workspace::MultiWorkspace;

fn session(name: &str, state: ClaudeState) -> ClaudeSession {
    ClaudeSession {
        key: SessionKey::Session(Host::Local, name.into()),
        host: Host::Local,
        name: name.into(),
        state,
        doing: "Working".into(),
        folder: None,
        background: false,
        attach_id: None,
        started_at: None,
        terminal: None,
    }
}

#[test]
fn test_rows_are_ordered_by_state_terminal_and_start() {
    let mut old = session("old", ClaudeState::Working);
    old.started_at = Some(1);
    let mut new = session("new", ClaudeState::Working);
    new.started_at = Some(2);
    let mut here = session("here", ClaudeState::Working);
    here.terminal = Some(EntityId::from(1u64));
    let rows = in_board_order(&[
        session("idle", ClaudeState::Idle),
        old,
        new,
        here,
        session("waiting", ClaudeState::NeedsAttention),
    ]);
    let names = rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>();
    assert_eq!(names, ["waiting", "here", "new", "old", "idle"]);
}

#[test]
fn test_row_details() {
    for (milliseconds, age) in [
        (0, "0m"),
        (12 * 60_000, "12m"),
        (3 * 3_600_000, "3h"),
        (2 * 86_400_000, "2d"),
        (130 * 86_400_000, "4mo"),
        (800 * 86_400_000, "2y"),
    ] {
        assert_eq!(format_age(milliseconds), age);
    }

    let home = Path::new("/home/me");
    assert_eq!(with_tilde("/home/me/code", &Host::Local, home), "~/code");
    assert_eq!(with_tilde("/home/me", &Host::Local, home), "~");
    assert_eq!(with_tilde("/home/meg", &Host::Local, home), "/home/meg");
    let remote = Host::Remote("wsl".into());
    assert_eq!(with_tilde("/home/you/code", &remote, home), "~/code");
    assert_eq!(with_tilde("/srv/code", &remote, home), "/srv/code");

    let mut row = session("a", ClaudeState::Working);
    row.folder = Some("/home/you/code".into());
    row.host = remote;
    row.background = true;
    row.started_at = Some(0);
    assert_eq!(
        row_details(&row, Some("Ubuntu"), 60_000, home),
        "Working · ~/code · Ubuntu · background · 1m"
    );
    assert_eq!(
        row_details(&session("b", ClaudeState::Working), None, 0, home),
        "Working · outside Zed"
    );
}

#[test]
fn test_hook_settings_are_valid_json_for_all_events() {
    let settings: serde_json::Value = serde_json::from_str(&hook_settings_json()).unwrap();
    let hooks = settings["hooks"].as_object().unwrap();
    for event in [
        "PreToolUse",
        "PostToolUse",
        "Notification",
        "UserPromptSubmit",
        "Stop",
        "SubagentStop",
        "SessionStart",
        "SessionEnd",
    ] {
        let hook = &hooks[event][0]["hooks"][0];
        assert_eq!(hook["type"], "command", "{event}");
        assert_eq!(hook["command"], HOOK_COMMAND, "{event}");
    }
    assert_eq!(hooks["PreToolUse"][0]["matcher"], ALL_BUT_EDIT_TOOLS);
}

#[test]
fn test_attach_task() {
    let task = attach_task("a9f27b29", "Fix the tests");
    assert_eq!(task.command.as_deref(), Some("claude"));
    assert_eq!(task.args, ["attach", "a9f27b29"]);
    assert_eq!(task.id.0, "claude-attach-a9f27b29");
    assert_eq!(task.label, "Claude: Fix the tests");
}

async fn init_board_test(
    cx: &mut TestAppContext,
) -> (
    Rc<FakeRunner>,
    Entity<Project>,
    Entity<Workspace>,
    gpui::WindowHandle<MultiWorkspace>,
) {
    let runner = init_store(cx);
    // Before the workspace exists, so that it gets the actions.
    cx.update(init);
    let (project, workspace, window_handle) = init_claude_workspace(cx, false).await;
    cx.update(|cx| {
        for keymap in ["keymaps/default-linux.json", "keymaps/vim.json"] {
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx).unwrap(),
            );
        }
    });
    (runner, project, workspace, window_handle)
}

fn board(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<Entity<ClaudeBoard>> {
    cx.update(|_, cx| workspace.read(cx).items_of_type::<ClaudeBoard>(cx).next())
}

fn assert_focused(view: &Entity<impl Focusable>, cx: &mut VisualTestContext) {
    cx.update(|window, cx| assert!(view.focus_handle(cx).is_focused(window)));
}

fn selected_name(board: &Entity<ClaudeBoard>, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| {
        let board = board.read(cx);
        let rows = board.rows(cx);
        rows[board.selected_index(&rows)].name.clone()
    })
}

fn listing(names: &[&str]) -> PollOutcome {
    PollOutcome::Listed(
        names
            .iter()
            .enumerate()
            .map(|(index, name)| ListedSession {
                started_at: Some(100 - index as u64),
                ..listed(name, "/elsewhere")
            })
            .collect(),
    )
}

#[gpui::test]
async fn test_board_keys(cx: &mut TestAppContext) {
    let (runner, project, workspace, window_handle) = init_board_test(cx).await;
    for _ in 0..8 {
        runner.push(listing(&["one", "two", "three"]));
    }
    let (_pane, _terminal, other) =
        add_display_only_terminal(&project, window_handle, true, false, cx);
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    let board = board(&workspace, &mut cx).expect("the board is open");
    assert_focused(&board, &mut cx);

    for (keys, selected) in [
        ("j", "two"),
        ("j j", "three"),
        ("k", "two"),
        ("g g", "one"),
        ("shift-g", "three"),
        ("up", "two"),
    ] {
        cx.simulate_keystrokes(keys);
        assert_eq!(selected_name(&board, &mut cx), selected, "{keys}");
    }

    let calls = runner.calls().len();
    cx.simulate_keystrokes("r");
    cx.run_until_parked();
    assert_eq!(runner.calls().len(), calls + 1);

    // The sessions run outside Zed, so there is nothing to jump to.
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(workspace.read(cx).notification_ids().len(), 1));

    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    assert_focused(&other, &mut cx);
    let calls = runner.calls().len();
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(runner.calls().len(), calls, "a hidden board doesn't poll");

    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    assert_focused(&board, &mut cx);
    assert!(runner.calls().len() > calls);

    cx.simulate_keystrokes("q");
    cx.run_until_parked();
    assert!(self::board(&workspace, &mut cx).is_none());
    let terminals = cx.update(|_, cx| workspace.read(cx).items_of_type::<TerminalView>(cx).count());
    assert_eq!(terminals, 1);
}

#[gpui::test]
async fn test_opening_a_session_reveals_its_terminal(cx: &mut TestAppContext) {
    let (runner, project, workspace, window_handle) = init_board_test(cx).await;
    runner.push(listing(&["Fix"]));
    let (_pane, terminal, view) =
        add_display_only_terminal(&project, window_handle, false, false, cx);
    add_display_only_terminal(&project, window_handle, true, false, cx);
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    terminal.update(&mut cx, |terminal, cx| {
        terminal.breadcrumb_text = "\u{2733} Fix".into();
        cx.emit(terminal::Event::TitleChanged);
    });
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    let board = board(&workspace, &mut cx).expect("the board is open");
    assert_focused(&board, &mut cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_focused(&view, &mut cx);
}

fn row_names(board: &Entity<ClaudeBoard>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        let rows = board.read(cx).rows(cx);
        rows.into_iter().map(|row| row.name).collect()
    })
}

fn background_listing(names: &[&str], state: ClaudeState) -> PollOutcome {
    let PollOutcome::Listed(mut sessions) = listing(names) else {
        unreachable!();
    };
    for session in &mut sessions {
        session.kind = SessionKind::Background;
        session.attach_id = session.name.clone();
        session.state = state;
    }
    PollOutcome::Listed(sessions)
}

#[gpui::test]
async fn test_closing_background_sessions(cx: &mut TestAppContext) {
    let (runner, _project, workspace, window_handle) = init_board_test(cx).await;
    let waiting = ClaudeState::NeedsAttention;
    runner.push(background_listing(&["one", "two", "three"], waiting));
    runner.push(background_listing(&["one", "three"], waiting));
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    let board = board(&workspace, &mut cx).expect("the board is open");

    cx.simulate_keystrokes("j d d");
    cx.run_until_parked();

    assert_eq!(runner.removed(), ["two"]);
    assert_eq!(row_names(&board, &mut cx), ["one", "three"]);
    assert_eq!(selected_name(&board, &mut cx), "three");

    *runner.removal_error.borrow_mut() = Some("unpushed commits".into());
    cx.simulate_keystrokes("delete");
    cx.run_until_parked();

    assert_eq!(runner.removed(), ["two", "three"]);
    assert_eq!(row_names(&board, &mut cx), ["one", "three"]);
    cx.update(|_, cx| assert_eq!(workspace.read(cx).notification_ids().len(), 1));
}

#[gpui::test]
async fn test_closing_a_working_session_asks_first(cx: &mut TestAppContext) {
    let (runner, _project, _workspace, window_handle) = init_board_test(cx).await;
    runner.push(background_listing(&["one"], ClaudeState::Working));
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();

    cx.simulate_keystrokes("delete");
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(runner.removed().is_empty());

    cx.simulate_keystrokes("delete");
    cx.run_until_parked();
    cx.simulate_prompt_answer("Close");
    cx.run_until_parked();
    assert_eq!(runner.removed(), ["one"]);
}

#[gpui::test]
async fn test_closing_a_session_closes_its_terminal(cx: &mut TestAppContext) {
    let (runner, project, workspace, window_handle) = init_board_test(cx).await;
    runner.push(listing(&["Fix"]));
    let (_pane, terminal, _view) =
        add_display_only_terminal(&project, window_handle, false, false, cx);
    let (_pane, _terminal, other) =
        add_display_only_terminal(&project, window_handle, true, false, cx);
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    terminal.update(&mut cx, |terminal, cx| {
        terminal.breadcrumb_text = "\u{2733} Fix".into();
        cx.emit(terminal::Event::TitleChanged);
    });
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();

    cx.simulate_keystrokes("delete");
    cx.run_until_parked();

    let terminals = cx.update(|_, cx| {
        workspace
            .read(cx)
            .items_of_type::<TerminalView>(cx)
            .map(|view| view.entity_id())
            .collect::<Vec<_>>()
    });
    assert_eq!(terminals, [other.entity_id()]);
    assert!(runner.removed().is_empty());
}

#[gpui::test]
async fn test_a_session_outside_zed_is_not_closed(cx: &mut TestAppContext) {
    let (runner, _project, workspace, window_handle) = init_board_test(cx).await;
    runner.push(listing(&["one", "two"]));
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    let board = board(&workspace, &mut cx).expect("the board is open");

    cx.simulate_keystrokes("delete");
    cx.run_until_parked();

    assert!(runner.removed().is_empty());
    assert_eq!(selected_name(&board, &mut cx), "one");
    cx.update(|_, cx| assert_eq!(workspace.read(cx).notification_ids().len(), 1));
}

#[gpui::test]
async fn test_selection_follows_its_session_between_sections(cx: &mut TestAppContext) {
    let (runner, _project, workspace, window_handle) = init_board_test(cx).await;
    runner.push(listing(&["one", "two", "three"]));
    let PollOutcome::Listed(mut sessions) = listing(&["one", "two", "three"]) else {
        unreachable!();
    };
    sessions[1].state = ClaudeState::NeedsAttention;
    runner.push(PollOutcome::Listed(sessions));
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    let board = board(&workspace, &mut cx).expect("the board is open");
    cx.simulate_keystrokes("j");
    assert_eq!(selected_name(&board, &mut cx), "two");

    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();

    assert_eq!(selected_name(&board, &mut cx), "two");
    cx.update(|_, cx| assert_eq!(board.read(cx).rows(cx)[0].name, "two"));
}

#[gpui::test]
async fn test_a_slow_listing_is_not_asked_for_twice(cx: &mut TestAppContext) {
    let (_runner, _project, workspace, window_handle) = init_board_test(cx).await;
    let calls = Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        let calls = calls.clone();
        ClaudeSessionStore::global(cx).update(cx, |store, _| {
            store.list_sessions = Rc::new(move |_, _, cx| {
                calls.set(calls.get() + 1);
                cx.spawn(async move |_| std::future::pending().await)
            });
        });
    });
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_keystrokes("alt-shift-j");
    cx.run_until_parked();
    assert!(board(&workspace, &mut cx).is_some());

    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();

    assert_eq!(calls.get(), 1);
}

#[gpui::test]
async fn test_showing_terminals_in_the_dock_and_other_workspaces(cx: &mut TestAppContext) {
    let (_runner, project, workspace, window_handle) = init_board_test(cx).await;
    window_handle
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let panel = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
                workspace.add_panel(panel, window, cx);
            })
        })
        .unwrap();
    // `cat` waits for input, so the task keeps running.
    let docked = SpawnInTerminal {
        command: Some("cat".into()),
        reveal_target: RevealTarget::Dock,
        ..SpawnInTerminal::default()
    };
    let docked = window_handle
        .update(cx, |_, window, cx| {
            let panel = workspace.read(cx).panel::<TerminalPanel>(cx).unwrap();
            panel.update(cx, |panel, cx| panel.spawn_task(&docked, window, cx))
        })
        .unwrap()
        .await
        .unwrap();
    cx.run_until_parked();
    let docked = docked.entity_id();
    let docked = cx.read(|cx| {
        workspace
            .read(cx)
            .panel::<TerminalPanel>(cx)
            .unwrap()
            .read(cx)
            .panes()
            .into_iter()
            .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
            .find(|view| view.read(cx).terminal.entity_id() == docked)
            .unwrap()
    });
    let fs = project.read_with(cx, |project, _| project.fs().clone());
    let other_project = Project::test(fs, [], cx).await;
    window_handle
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(other_project, window, cx);
        })
        .unwrap();
    let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
    cx.run_until_parked();

    cx.update(|_, cx| show_terminal(docked.entity_id(), cx));
    cx.run_until_parked();

    let shown = window_handle
        .read_with(&cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        })
        .unwrap();
    assert_eq!(shown, workspace);
    assert_focused(&docked, &mut cx);
}
