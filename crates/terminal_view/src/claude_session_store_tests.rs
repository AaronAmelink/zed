use super::*;
use crate::{
    claude_code::ClaudeState,
    claude_launch::tests::{add_project_worktree, init_claude_workspace},
    claude_notifications::{SystemNotifier, set_system_notifier},
    claude_sessions::SessionKind,
};
use gpui::{EntityId, SharedString, TestAppContext, UpdateGlobal as _};
use pretty_assertions::assert_eq;
use serde_json::json;
use std::{cell::RefCell, collections::VecDeque};
use util::path;

/// Stands in for `claude agents --json`: answers with the queued outcomes,
/// then with empty listings.
#[derive(Default)]
pub(crate) struct FakeRunner {
    outcomes: RefCell<VecDeque<PollOutcome>>,
    calls: RefCell<Vec<(Host, Duration)>>,
    removed: RefCell<Vec<String>>,
    pub removal_error: RefCell<Option<String>>,
}

impl FakeRunner {
    pub fn push(&self, outcome: PollOutcome) {
        self.outcomes.borrow_mut().push_back(outcome);
    }

    pub fn calls(&self) -> Vec<(Host, Duration)> {
        self.calls.borrow().clone()
    }

    pub fn removed(&self) -> Vec<String> {
        self.removed.borrow().clone()
    }
}

pub(crate) fn init_store(cx: &mut TestAppContext) -> Rc<FakeRunner> {
    let runner = Rc::new(FakeRunner::default());
    cx.update(|cx| {
        init(cx);
        ClaudeSessionStore::global(cx).update(cx, |store, _| {
            store.list_sessions = Rc::new({
                let runner = runner.clone();
                move |target, timeout, _| {
                    runner.calls.borrow_mut().push((target.host, timeout));
                    let outcome = runner.outcomes.borrow_mut().pop_front();
                    Task::ready(outcome.unwrap_or(PollOutcome::Listed(Vec::new())))
                }
            });
            store.remove_session = Rc::new({
                let runner = runner.clone();
                move |_, attach_id, _| {
                    runner.removed.borrow_mut().push(attach_id);
                    Task::ready(match runner.removal_error.borrow_mut().take() {
                        Some(reason) => Err(anyhow!(reason)),
                        None => Ok(()),
                    })
                }
            });
        });
    });
    runner
}

pub(crate) fn listed(name: &str, cwd: &str) -> ListedSession {
    ListedSession {
        session_id: format!("id of {name}"),
        attach_id: None,
        cwd: Some(cwd.into()),
        kind: SessionKind::Interactive,
        started_at: None,
        name: Some(name.into()),
        state: ClaudeState::Idle,
        unknown_status: None,
    }
}

type OnResponse = Box<dyn FnOnce(&mut App)>;

#[derive(Default)]
struct Notifications {
    shown: Vec<(SharedString, SharedString, SharedString)>,
    responses: Vec<OnResponse>,
    dismissed: Vec<SharedString>,
}

impl Global for Notifications {}

fn fake_notifications(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(Notifications::default());
        set_system_notifier(
            SystemNotifier {
                show: |cx, tag, title, body, on_response| {
                    let notifications = cx.global_mut::<Notifications>();
                    notifications.shown.push((tag, title, body));
                    notifications.responses.push(on_response);
                },
                dismiss: |cx, tag| cx.global_mut::<Notifications>().dismissed.push(tag),
            },
            cx,
        );
    });
}

fn shown(cx: &mut TestAppContext) -> Vec<(SharedString, SharedString, SharedString)> {
    cx.read(|cx| cx.global::<Notifications>().shown.clone())
}

fn dismissed(cx: &mut TestAppContext) -> Vec<SharedString> {
    cx.read(|cx| cx.global::<Notifications>().dismissed.clone())
}

fn sessions(cx: &mut TestAppContext) -> Vec<ClaudeSession> {
    cx.read(|cx| ClaudeSessionStore::global(cx).read(cx).sessions().to_vec())
}

fn problems(cx: &mut TestAppContext) -> Vec<String> {
    cx.read(|cx| {
        ClaudeSessionStore::global(cx)
            .read(cx)
            .problems()
            .map(str::to_string)
            .collect()
    })
}

fn hook(event: &str, project_id: u64, cx: &mut TestAppContext) {
    let input = ClaudeHookInput {
        hook_event_name: event.into(),
        session_id: Some("s".into()),
        cwd: Some(path!("/project").into()),
        message: (event == "Notification").then(|| "Allow Bash?".into()),
        ..ClaudeHookInput::default()
    };
    cx.update(|cx| record_hook_event(Some(project_id), &input, cx));
    cx.run_until_parked();
}

fn set_board_visible(board: u64, visible: bool, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ClaudeSessionStore::global(cx).update(cx, |store, cx| {
            store.set_board_visible(EntityId::from(board), visible, cx)
        })
    });
    cx.run_until_parked();
}

#[test]
fn test_interpret_output() {
    assert!(matches!(
        interpret_output(Some(1), "hi\n[]\n"),
        PollOutcome::Listed(sessions) if sessions.is_empty()
    ));
    assert!(matches!(
        interpret_output(Some(127), ""),
        PollOutcome::NotInstalled
    ));
    for exit_code in [Some(0), Some(1), None] {
        assert!(matches!(
            interpret_output(exit_code, "oops"),
            PollOutcome::Failed(_)
        ));
    }
}

#[test]
fn test_interpret_removal() {
    assert!(interpret_removal(Some(0), "a warning").is_ok());
    for (exit_code, error_output, reason) in [
        (
            Some(1),
            "No session matching 'a'\n",
            "No session matching 'a'",
        ),
        (Some(1), "", "claude rm exited with code 1"),
        (None, "", "claude rm was terminated"),
    ] {
        let error = interpret_removal(exit_code, error_output).unwrap_err();
        assert_eq!(error.to_string(), reason);
    }
}

#[gpui::test]
async fn test_polls_only_while_a_board_is_visible(cx: &mut TestAppContext) {
    let (_project, _workspace, _window) = init_claude_workspace(cx, false).await;
    let runner = init_store(cx);
    cx.run_until_parked();
    assert_eq!(runner.calls(), []);

    set_board_visible(1, true, cx);
    set_board_visible(2, true, cx);
    assert_eq!(runner.calls(), [(Host::Local, POLL_TIMEOUT)]);
    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS);
    cx.run_until_parked();
    assert_eq!(runner.calls().len(), 2);

    set_board_visible(1, false, cx);
    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS);
    cx.run_until_parked();
    assert_eq!(runner.calls().len(), 3);

    set_board_visible(2, false, cx);
    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS * 3);
    cx.run_until_parked();
    assert_eq!(runner.calls().len(), 3);
}

#[gpui::test]
async fn test_failures_are_reported_per_host(cx: &mut TestAppContext) {
    let (_project, _workspace, _window) = init_claude_workspace(cx, false).await;
    let runner = init_store(cx);
    runner.push(PollOutcome::Listed(vec![listed("Fix", "/project")]));
    runner.push(PollOutcome::Failed("it broke".into()));
    runner.push(PollOutcome::NotInstalled);

    set_board_visible(1, true, cx);
    assert_eq!(sessions(cx).len(), 1);
    assert_eq!(problems(cx), Vec::<String>::new());

    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS);
    cx.run_until_parked();
    assert_eq!(sessions(cx).len(), 1);
    assert_eq!(problems(cx), ["this computer: it broke"]);

    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS);
    cx.run_until_parked();
    assert_eq!(sessions(cx), []);
    assert_eq!(problems(cx), ["Claude Code was not found on this computer"]);
}

#[gpui::test]
async fn test_one_notification_per_wait(cx: &mut TestAppContext) {
    let (project, _workspace, _window) = init_claude_workspace(cx, false).await;
    init_store(cx);
    fake_notifications(cx);
    add_project_worktree(&project, json!({}), cx).await;
    let project_id = project.entity_id().as_u64();

    hook("Notification", project_id, cx);
    hook("Notification", project_id, cx);
    let notifications = shown(cx);
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].1.as_ref(), "project needs you");
    assert_eq!(
        notifications[0].2.as_ref(),
        format!("Allow Bash? · {}", path!("/project"))
    );
    assert_eq!(dismissed(cx), Vec::<SharedString>::new());

    hook("Stop", project_id, cx);
    assert_eq!(dismissed(cx), [notifications[0].0.clone()]);
    hook("Notification", project_id, cx);
    assert_eq!(shown(cx).len(), 2);
}

#[gpui::test]
async fn test_no_notification_when_turned_off(cx: &mut TestAppContext) {
    let (project, _workspace, _window) = init_claude_workspace(cx, false).await;
    init_store(cx);
    fake_notifications(cx);
    cx.update(|cx| {
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.claude_code = Some(settings::ClaudeCodeSettingsContent {
                    notify_when_waiting: Some(false),
                });
            });
        });
    });

    hook("Notification", project.entity_id().as_u64(), cx);
    assert_eq!(sessions(cx).len(), 1);
    assert_eq!(shown(cx), []);
}

#[gpui::test]
async fn test_no_notification_for_a_session_found_waiting(cx: &mut TestAppContext) {
    let (_project, _workspace, _window) = init_claude_workspace(cx, false).await;
    let runner = init_store(cx);
    fake_notifications(cx);
    let waiting = |name: &str| ListedSession {
        state: ClaudeState::NeedsAttention,
        ..listed(name, "/project")
    };
    runner.push(PollOutcome::Listed(vec![waiting("old")]));
    runner.push(PollOutcome::Listed(vec![waiting("old"), waiting("new")]));

    set_board_visible(1, true, cx);
    assert_eq!(shown(cx), []);
    cx.executor().advance_clock(PAUSE_BETWEEN_POLLS);
    cx.run_until_parked();
    let notifications = shown(cx);
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].1.as_ref(), "new needs you");
}

#[gpui::test]
async fn test_alerts_skip_the_focused_terminal(cx: &mut TestAppContext) {
    let (_project, _workspace, _window) = init_claude_workspace(cx, false).await;
    fake_notifications(cx);
    let session = ClaudeSession {
        key: crate::claude_sessions::SessionKey::Terminal(EntityId::from(7u64)),
        host: Host::Local,
        name: "Fix".into(),
        state: ClaudeState::NeedsAttention,
        doing: "Waiting for you".into(),
        folder: None,
        background: false,
        attach_id: None,
        started_at: None,
        terminal: Some(EntityId::from(7u64)),
    };
    let mut alerts = Alerts::default();
    let mut update = |focused: Option<u64>, cx: &mut TestAppContext| {
        cx.update(|cx| {
            alerts.update(
                std::slice::from_ref(&session),
                focused.map(EntityId::from),
                |_| false,
                cx,
            )
        });
    };

    update(Some(7), cx);
    update(None, cx);
    assert_eq!(shown(cx), []);

    let mut alerts = Alerts::default();
    cx.update(|cx| alerts.update(std::slice::from_ref(&session), None, |_| false, cx));
    cx.update(|cx| {
        alerts.update(
            std::slice::from_ref(&session),
            Some(EntityId::from(7u64)),
            |_| false,
            cx,
        )
    });
    assert_eq!(shown(cx).len(), 1);
    assert_eq!(dismissed(cx).len(), 1);
}
